#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#import <IOKit/pwr_mgt/IOPMLib.h>
#include <stdbool.h>

// 接受远程控制期间保持系统清醒: 同时阻止空闲系统睡眠与显示休眠.
// 任一断言可以单独失败, 只要显示断言建立就能满足防止熄屏的要求.
static IOPMAssertionID g_system_assertion = kIOPMNullAssertionID;
static IOPMAssertionID g_display_assertion = kIOPMNullAssertionID;
// 最近一次由本进程声明的用户活动断言, 下次声明前释放旧值.
static IOPMAssertionID g_activity_assertion = kIOPMNullAssertionID;

static bool synly_create_assertion(CFStringRef type, IOPMAssertionID *assertion) {
  IOReturn status = IOPMAssertionCreateWithName(type, kIOPMAssertionLevelOn,
                                                CFSTR("Synly remote control session"),
                                                assertion);
  if (status != kIOReturnSuccess) {
    *assertion = kIOPMNullAssertionID;
    NSLog(@"Synly: failed to create a power assertion (%d)", status);
    return false;
  }
  return true;
}

bool synly_awake_acquire(void) {
  if (g_system_assertion == kIOPMNullAssertionID) {
    synly_create_assertion(kIOPMAssertionTypePreventUserIdleSystemSleep,
                           &g_system_assertion);
  }
  if (g_display_assertion == kIOPMNullAssertionID) {
    synly_create_assertion(kIOPMAssertionTypePreventUserIdleDisplaySleep,
                           &g_display_assertion);
  }
  // 只有显示断言能确定防止熄屏时才报告成功, 否则回滚已经建立的系统断言.
  if (g_display_assertion == kIOPMNullAssertionID) {
    if (g_system_assertion != kIOPMNullAssertionID) {
      IOPMAssertionRelease(g_system_assertion);
      g_system_assertion = kIOPMNullAssertionID;
    }
    return false;
  }
  return true;
}

void synly_awake_release(void) {
  if (g_activity_assertion != kIOPMNullAssertionID) {
    IOPMAssertionRelease(g_activity_assertion);
    g_activity_assertion = kIOPMNullAssertionID;
  }
  if (g_system_assertion != kIOPMNullAssertionID) {
    IOPMAssertionRelease(g_system_assertion);
    g_system_assertion = kIOPMNullAssertionID;
  }
  if (g_display_assertion != kIOPMNullAssertionID) {
    IOPMAssertionRelease(g_display_assertion);
    g_display_assertion = kIOPMNullAssertionID;
  }
}

/// 返回距离最近一次本机用户输入的秒数, 无法获取时返回负数.
double synly_awake_idle_seconds(void) {
  return CGEventSourceSecondsSinceLastEventType(kCGEventSourceStateCombinedSessionState,
                                                kCGAnyInputEventType);
}

/// 向系统声明一次本机用户活动, 用于重置空闲计时器.
/// 部分受管控的电脑会忽略应用层电源请求, 但无法忽略真实的用户活动声明.
void synly_awake_declare_activity(void) {
  if (g_activity_assertion != kIOPMNullAssertionID) {
    IOPMAssertionRelease(g_activity_assertion);
    g_activity_assertion = kIOPMNullAssertionID;
  }
  IOReturn status = IOPMAssertionDeclareUserActivity(
      CFSTR("Synly remote control activity"), kIOPMUserActiveLocal,
      &g_activity_assertion);
  if (status != kIOReturnSuccess) {
    g_activity_assertion = kIOPMNullAssertionID;
    NSLog(@"Synly: failed to declare user activity (%d)", status);
  }
}
