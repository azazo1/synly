//! 接受远程控制期间保持系统清醒, 防止被控端空闲熄屏.
//!
//! 该守卫由输入接收运行时持有: 只要本机在接受控制 (输入通道已建立),
//! 系统就不会因空闲进入休眠或关闭显示. 发送控制以及其他角色不触发.
//!
//! 部分受 MDM/组策略管控的电脑会忽略应用层的电源请求, 因此除平台断言外,
//! 守卫还会在用户实际空闲时周期性声明一次用户活动, 重置系统的空闲计时器.
//! 用户正在操作时不注入任何活动, 避免干扰本机操作或抢占焦点.

use std::sync::Mutex;
use std::time::Duration;

/// 检查用户是否空闲的间隔.
const ACTIVITY_CHECK_INTERVAL: Duration = Duration::from_secs(15);
/// 空闲达到该时长后才补充活动, 用户正在操作时保持安静.
const IDLE_THRESHOLD: Duration = Duration::from_secs(15);

static STATE: Mutex<State> = Mutex::new(State {
    holders: 0,
    platform: None,
});

struct State {
    holders: usize,
    platform: Option<platform::Handle>,
}

/// 保持系统清醒的守卫, 最后一个守卫释放时撤销平台电源断言.
pub(crate) struct KeepAwake {
    _private: (),
}

impl KeepAwake {
    /// 获取保持清醒守卫. 平台不支持或电源断言建立失败时返回 None.
    pub(crate) fn acquire() -> Option<Self> {
        let mut state = STATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.holders == 0 {
            match platform::Handle::acquire() {
                Some(handle) => {
                    state.platform = Some(handle);
                    tracing::info!("开始接受远程控制, 保持系统清醒");
                }
                None => {
                    tracing::warn!("当前平台无法保持系统清醒, 接受控制期间系统仍可能空闲休眠或熄屏");
                    return None;
                }
            }
        }
        state.holders += 1;
        Some(Self { _private: () })
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        let platform = {
            let mut state = STATE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.holders = state.holders.saturating_sub(1);
            if state.holders == 0 {
                state.platform.take()
            } else {
                None
            }
        };
        // 在锁外释放平台资源, 撤销断言可能需要等待平台线程退出.
        if let Some(handle) = platform {
            drop(handle);
            tracing::info!("远程控制已结束, 恢复系统默认电源策略");
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{ACTIVITY_CHECK_INTERVAL, IDLE_THRESHOLD};
    use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
    use std::thread::{Builder, JoinHandle};

    unsafe extern "C" {
        /// 建立系统与显示电源断言, 返回显示断言是否生效.
        fn synly_awake_acquire() -> bool;
        fn synly_awake_release();
        /// 距离最近一次本机用户输入的秒数, 无法获取时返回负数.
        fn synly_awake_idle_seconds() -> f64;
        /// 向系统声明一次本机用户活动.
        fn synly_awake_declare_activity();
    }

    /// 电源断言配合空闲时的活动声明, 覆盖强制熄屏策略.
    pub(super) struct Handle {
        stop: Option<Sender<()>>,
        thread: Option<JoinHandle<()>>,
    }

    impl Handle {
        pub(super) fn acquire() -> Option<Self> {
            if !unsafe { synly_awake_acquire() } {
                return None;
            }
            let (stop, wait) = channel();
            let thread = Builder::new()
                .name("synly-keep-awake".to_string())
                .spawn(move || {
                    loop {
                        match wait.recv_timeout(ACTIVITY_CHECK_INTERVAL) {
                            Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                            Err(RecvTimeoutError::Timeout) => {
                                // 只在用户实际空闲时声明活动, 正在操作的用户不受打扰.
                                let idle = unsafe { synly_awake_idle_seconds() };
                                if idle < 0.0 || idle >= IDLE_THRESHOLD.as_secs_f64() {
                                    unsafe { synly_awake_declare_activity() };
                                    tracing::debug!(idle_seconds = idle, "系统空闲, 已声明用户活动");
                                }
                            }
                        }
                    }
                })
                .ok();
            let Some(thread) = thread else {
                unsafe { synly_awake_release() };
                return None;
            };
            Some(Self {
                stop: Some(stop),
                thread: Some(thread),
            })
        }
    }

    impl Drop for Handle {
        fn drop(&mut self) {
            drop(self.stop.take());
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
            unsafe { synly_awake_release() };
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::{ACTIVITY_CHECK_INTERVAL, IDLE_THRESHOLD};
    use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
    use std::thread::{Builder, JoinHandle};
    use std::time::Duration;
    use windows_sys::Win32::System::Power::{
        ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
    };
    use windows_sys::Win32::System::SystemInformation::GetTickCount;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetLastInputInfo, LASTINPUTINFO, MOUSEEVENTF_MOVE, mouse_event,
    };

    /// SetThreadExecutionState 的作用域是调用线程, 因此在一个专用线程上维持状态.
    /// 同一线程定期检查系统空闲时长, 仅在本机用户没有操作时补充一次轻微鼠标活动,
    /// 用于对抗忽略电源请求的管控策略.
    pub(super) struct Handle {
        stop: Option<Sender<()>>,
        thread: Option<JoinHandle<()>>,
    }

    fn idle_duration() -> Option<Duration> {
        let mut info = LASTINPUTINFO {
            cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        if unsafe { GetLastInputInfo(&mut info) } == 0 {
            return None;
        }
        let now = unsafe { GetTickCount() };
        Some(Duration::from_millis(
            now.wrapping_sub(info.dwTime) as u64,
        ))
    }

    /// 指针移动 1 像素后立即回位, 只用于刷新系统空闲计时器.
    fn nudge_mouse() {
        unsafe {
            mouse_event(MOUSEEVENTF_MOVE, 1, 0, 0, 0);
            mouse_event(MOUSEEVENTF_MOVE, -1, 0, 0, 0);
        }
    }

    impl Handle {
        pub(super) fn acquire() -> Option<Self> {
            let (stop, wait) = channel();
            let thread = Builder::new()
                .name("synly-keep-awake".to_string())
                .spawn(move || {
                    let previous = unsafe {
                        SetThreadExecutionState(
                            ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED,
                        )
                    };
                    if previous == 0 {
                        tracing::warn!("SetThreadExecutionState 调用失败, 接受控制期间系统仍可能熄屏");
                    }
                    // 线程存活期间 ES_CONTINUOUS 持续生效.
                    loop {
                        match wait.recv_timeout(ACTIVITY_CHECK_INTERVAL) {
                            Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                            Err(RecvTimeoutError::Timeout) => {
                                // 无法读取空闲时长时保持安静, 不干扰用户操作.
                                let idle = idle_duration();
                                if idle.is_some_and(|idle| idle >= IDLE_THRESHOLD) {
                                    nudge_mouse();
                                    tracing::debug!(?idle, "系统空闲, 已模拟轻微鼠标活动");
                                }
                            }
                        }
                    }
                    unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
                })
                .ok()?;
            Some(Self {
                stop: Some(stop),
                thread: Some(thread),
            })
        }
    }

    impl Drop for Handle {
        fn drop(&mut self) {
            drop(self.stop.take());
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod platform {
    /// 其他平台暂未实现电源断言, 由调用的 None 分支记录提示.
    pub(super) struct Handle;

    impl Handle {
        pub(super) fn acquire() -> Option<Self> {
            None
        }
    }
}
