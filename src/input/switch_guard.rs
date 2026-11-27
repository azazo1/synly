use std::time::Duration;
use tokio::time::Instant;

// 输入事件没有单独的停止通知, 用短暂的事件空窗识别停止, 再单独开始冷却.
const STOP_DETECTION_INTERVAL: Duration = Duration::from_millis(50);
const SWITCH_COOLDOWN: Duration = Duration::from_millis(300);

#[derive(Default)]
enum Phase {
    #[default]
    Ready,
    AwaitingStop,
    CoolingUntil(Instant),
}

#[derive(Default)]
pub(super) struct SwitchGuard {
    phase: Phase,
    last_motion: Option<Instant>,
    pressed: bool,
}

impl SwitchGuard {
    pub(super) fn press(&mut self, now: Instant) {
        if !matches!(self.phase, Phase::AwaitingStop) {
            tracing::debug!("按键使当前鼠标轨迹禁止切换, 等待鼠标停止");
        }
        self.phase = Phase::AwaitingStop;
        self.pressed = true;
        // 无移动记录时也从此次按下开始观察, 不沿用此前的空闲时间.
        self.last_motion = Some(now);
    }

    pub(super) fn update_pressed(&mut self, pressed: bool, now: Instant) {
        if pressed && !self.pressed {
            self.press(now);
        }
        self.pressed = pressed;
    }

    pub(super) fn poll(&mut self, now: Instant, moved: bool) {
        if moved {
            self.last_motion = Some(now);
        }
        match self.phase {
            Phase::AwaitingStop
                if self
                    .last_motion
                    .is_some_and(|last| now.duration_since(last) >= STOP_DETECTION_INTERVAL) =>
            {
                // 冷却从识别到停止时开始. 之后的移动不会重置或延长截止时间.
                self.phase = Phase::CoolingUntil(now + SWITCH_COOLDOWN);
                tracing::debug!("鼠标已停止, 开始切换冷却");
            }
            Phase::CoolingUntil(until) if now >= until => {
                if !self.pressed {
                    self.phase = Phase::Ready;
                    tracing::debug!("切换冷却结束, 允许鼠标穿越边缘");
                } else if moved {
                    // 冷却结束后仍按住并移动, 新轨迹仍需再次停止才能解除阻断.
                    self.press(now);
                }
            }
            _ => {}
        }
    }

    pub(super) fn can_switch(&self) -> bool {
        matches!(self.phase, Phase::Ready) && !self.pressed
    }
}

#[cfg(test)]
mod tests {
    use super::{STOP_DETECTION_INTERVAL, SWITCH_COOLDOWN, SwitchGuard};
    use std::time::Duration;
    use tokio::time::Instant;

    #[test]
    fn clean_motion_can_switch_without_delay() {
        let mut guard = SwitchGuard::default();
        guard.poll(Instant::now(), true);
        assert!(guard.can_switch());
    }

    #[test]
    fn release_does_not_unblock_a_continuous_trajectory() {
        let start = Instant::now();
        let mut guard = SwitchGuard::default();
        guard.press(start);
        guard.update_pressed(false, start);
        for step in 1..=100 {
            guard.poll(start + Duration::from_millis(step * 10), true);
            assert!(!guard.can_switch());
        }
    }

    #[test]
    fn stop_starts_a_fixed_cooldown_even_if_motion_resumes() {
        let start = Instant::now();
        let mut guard = SwitchGuard::default();
        guard.press(start);
        guard.update_pressed(false, start);
        let stopped = start + STOP_DETECTION_INTERVAL;
        guard.poll(stopped, false);
        assert!(!guard.can_switch());
        for step in 1..30 {
            guard.poll(stopped + Duration::from_millis(step * 10), true);
            assert!(!guard.can_switch());
        }
        guard.poll(stopped + SWITCH_COOLDOWN, true);
        assert!(guard.can_switch());
    }

    #[test]
    fn motion_before_stop_detection_keeps_waiting() {
        let start = Instant::now();
        let mut guard = SwitchGuard::default();
        guard.press(start);
        guard.update_pressed(false, start);
        guard.poll(
            start + STOP_DETECTION_INTERVAL - Duration::from_millis(1),
            false,
        );
        guard.poll(start + STOP_DETECTION_INTERVAL, true);
        guard.poll(start + STOP_DETECTION_INTERVAL * 2, false);
        guard.poll(start + STOP_DETECTION_INTERVAL + SWITCH_COOLDOWN, true);
        assert!(!guard.can_switch());
        guard.poll(start + STOP_DETECTION_INTERVAL * 2 + SWITCH_COOLDOWN, true);
        assert!(guard.can_switch());
    }

    #[test]
    fn another_press_requires_another_stop_and_cooldown() {
        let start = Instant::now();
        let mut guard = SwitchGuard::default();
        guard.press(start);
        guard.update_pressed(false, start);
        guard.poll(start + STOP_DETECTION_INTERVAL, false);
        let pressed_again = start + STOP_DETECTION_INTERVAL + SWITCH_COOLDOWN / 2;
        guard.press(pressed_again);
        guard.update_pressed(false, pressed_again);
        guard.poll(start + STOP_DETECTION_INTERVAL + SWITCH_COOLDOWN, true);
        assert!(!guard.can_switch());
        let stopped_again = start + STOP_DETECTION_INTERVAL * 2 + SWITCH_COOLDOWN;
        guard.poll(stopped_again, false);
        guard.poll(stopped_again + SWITCH_COOLDOWN, true);
        assert!(guard.can_switch());
    }

    #[test]
    fn held_input_cannot_cross_after_cooldown() {
        let start = Instant::now();
        let mut guard = SwitchGuard::default();
        guard.update_pressed(true, start);
        guard.poll(start + STOP_DETECTION_INTERVAL, false);
        let resumed = start + STOP_DETECTION_INTERVAL + SWITCH_COOLDOWN;
        guard.poll(resumed, true);
        assert!(!guard.can_switch());
        guard.update_pressed(false, resumed);
        guard.poll(resumed + SWITCH_COOLDOWN, true);
        assert!(!guard.can_switch());
    }
}
