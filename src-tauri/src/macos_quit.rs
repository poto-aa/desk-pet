//! macOS 退出闸门。
//!
//! Dock 图标（应用菜单）的「退出」和 Cmd+Q 都会让 AppKit 向
//! `NSApplicationDelegate` 询问 `applicationShouldTerminate:`，然后再退出。
//! 这里给 tao 的 delegate 补上这个方法：不真正退出，只把 Dock 图标藏起来，
//! 桌宠窗口和菜单栏图标继续留在后台。
//!
//! 菜单栏和桌宠右键菜单里的「退出桌宠」走 `AppHandle::exit`，它直接结束事件
//! 循环、不经过这条终止请求，所以真正的退出入口不受影响。

use std::cell::RefCell;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};

use block2::RcBlock;
use objc2::ffi::class_addMethod;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Imp, ProtocolObject, Sel};
use objc2::{class, msg_send, sel, MainThreadMarker};
use objc2_app_kit::{NSWorkspace, NSWorkspaceWillPowerOffNotification};
use objc2_foundation::{NSNotification, NSObjectProtocol};
use serde_json::json;
use tauri::AppHandle;

use crate::interaction_log;

/// `NSApplicationTerminateReply`：允许终止 / 取消终止。
const TERMINATE_NOW: isize = 1;
const TERMINATE_CANCEL: isize = 0;

/// 注销或关机时 AppKit 同样会走终止请求，此时必须放行，
/// 否则桌宠会挡住系统注销。
static POWER_OFF: AtomicBool = AtomicBool::new(false);

thread_local! {
    static APP: RefCell<Option<AppHandle>> = const { RefCell::new(None) };
    static POWER_OFF_OBSERVER: RefCell<Option<Retained<ProtocolObject<dyn NSObjectProtocol>>>> =
        const { RefCell::new(None) };
}

/// 给 `NSApp.delegate` 补一个 `applicationShouldTerminate:`。
///
/// 只新增这一个方法，delegate 上 tao 自己的其它回调（窗口、URL 打开等）完全不受影响。
pub fn install(app: &AppHandle) -> Result<(), String> {
    let _main = MainThreadMarker::new().ok_or("main-thread-unavailable")?;
    // NSApp.delegate 是 tao 注册的 AppDelegate 实例；
    // 用消息发送取它，避免依赖 objc2-app-kit 的 NSApplicationDelegate 绑定。
    let ns_app: *mut AnyObject = unsafe { msg_send![class!(NSApplication), sharedApplication] };
    let ns_app = unsafe { ns_app.as_ref() }.ok_or("app-unavailable")?;
    let delegate: *mut AnyObject = unsafe { msg_send![ns_app, delegate] };
    let delegate = unsafe { delegate.as_ref() }.ok_or("app-delegate-unavailable")?;
    APP.with(|slot| *slot.borrow_mut() = Some(app.clone()));
    observe_power_off();

    // 返回类型 NSApplicationTerminateReply 是 NSInteger，编码为 "q@:@"。
    let added = unsafe {
        class_addMethod(
            delegate.class() as *const AnyClass as *mut AnyClass,
            sel!(applicationShouldTerminate:),
            should_terminate_imp(),
            c"q@:@".as_ptr(),
        )
    };
    if !added.as_bool() {
        return Err("terminate-hook-rejected".into());
    }
    Ok(())
}

fn should_terminate_imp() -> Imp {
    // 把不同的方法签名擦成 objc2 的通用 Imp：AppKit 按 `class_addMethod`
    // 里登记的编码调用，签名与 `q@:@` 一致。
    unsafe { std::mem::transmute::<*const (), Imp>(should_terminate as *const ()) }
}

unsafe extern "C-unwind" fn should_terminate(
    _delegate: &AnyObject,
    _selector: Sel,
    _sender: *mut AnyObject,
) -> isize {
    if POWER_OFF.load(Ordering::Relaxed) {
        return TERMINATE_NOW;
    }
    // AppKit 在主线程调用 delegate 方法，正好是 Tauri 的桌面事件线程。
    let Some(app) = APP.with(|slot| slot.borrow().clone()) else {
        return TERMINATE_CANCEL;
    };
    // Accessory 策略让 Dock 图标消失，窗口和菜单栏图标都保留。
    let result = app.set_activation_policy(tauri::ActivationPolicy::Accessory);
    interaction_log::log(
        &app,
        "dock-quit-suppressed",
        json!({
            "source": "dock",
            "result": if result.is_ok() { "dock-icon-hidden" } else { "failed" },
            "error": result.err().map(|error| error.to_string()),
        }),
    );
    TERMINATE_CANCEL
}

fn observe_power_off() {
    let block = RcBlock::new(|_: NonNull<NSNotification>| {
        POWER_OFF.store(true, Ordering::Relaxed);
    });
    let observer = unsafe {
        NSWorkspace::sharedWorkspace()
            .notificationCenter()
            .addObserverForName_object_queue_usingBlock(
                Some(NSWorkspaceWillPowerOffNotification),
                None,
                None,
                &block,
            )
    };
    POWER_OFF_OBSERVER.with(|slot| *slot.borrow_mut() = Some(observer));
}
