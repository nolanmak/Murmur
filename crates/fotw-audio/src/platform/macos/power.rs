//! System power notifications for both the recorder and the headless daemon.

use std::ffi::c_void;
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};

use cidre::{arc, cf};

use crate::device_change::{DeviceChangeKind, DeviceChangeSignal};
use crate::error::TapError;

// IOKit/IOMessage.h, in the common IOKit message subsystem.
const CAN_SYSTEM_SLEEP: u32 = 0xe000_0270;
const SYSTEM_WILL_SLEEP: u32 = 0xe000_0280;
const SYSTEM_HAS_POWERED_ON: u32 = 0xe000_0300;

struct RunLoopHandle(arc::R<cf::RunLoop>);

// SAFETY: The retained loop is moved only to schedule a block and wake the
// loop, both of which Core Foundation permits from another thread.
unsafe impl Send for RunLoopHandle {}

pub(super) struct PowerWatcher {
    run_loop: RunLoopHandle,
    thread: Option<JoinHandle<()>>,
}

impl PowerWatcher {
    pub(super) fn watch(signal: Arc<DeviceChangeSignal>) -> Result<Self, TapError> {
        let (ready, registration) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("fotw-power".into())
            .spawn(move || {
                // Registration, delivery and deregistration all live on this
                // run-loop thread, so the callback context outlives every call.
                let mut context = Context {
                    connection: 0,
                    signal,
                };
                let context = &raw mut context;
                let mut port = std::ptr::null_mut();
                let mut notifier = 0;
                // SAFETY: The context and out parameters are live and the
                // callback has the IOServiceInterestCallback ABI.
                let connection = unsafe {
                    IORegisterForSystemPower(
                        context.cast(),
                        &mut port,
                        on_power_message,
                        &mut notifier,
                    )
                };
                // SAFETY: The context is still live and the run loop has
                // not started delivering messages.
                unsafe { (*context).connection = connection };
                if connection != 0 {
                    // SAFETY: A successful registration owns the port.
                    if let Some(source) =
                        unsafe { IONotificationPortGetRunLoopSource(port).as_ref() }
                    {
                        let run_loop = cf::RunLoop::current();
                        run_loop.add_src(source, cf::RunLoopMode::default());
                        if ready.send(RunLoopHandle(run_loop.retained())).is_ok() {
                            cf::RunLoop::run();
                        }
                        run_loop.remove_src(source, cf::RunLoopMode::default());
                    }
                    // SAFETY: These handles belong to this registration and
                    // no callback can run after leaving its run loop.
                    unsafe {
                        IODeregisterForSystemPower(&mut notifier);
                        IONotificationPortDestroy(port);
                        IOServiceClose(connection);
                    }
                }
            })
            .map_err(|error| TapError::platform(format!("start power watcher: {error}")))?;
        match registration.recv() {
            Ok(run_loop) => Ok(Self {
                run_loop,
                thread: Some(thread),
            }),
            Err(_) => {
                let _ = thread.join();
                Err(TapError::platform(
                    "could not register for macOS power notifications",
                ))
            }
        }
    }
}

impl Drop for PowerWatcher {
    fn drop(&mut self) {
        // Enqueue the stop so it also works if Drop wins the race with run().
        self.run_loop
            .0
            .perform_mut_in_mode(cf::RunLoopMode::default(), || cf::RunLoop::current().stop());
        self.run_loop.0.wakeup();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Context {
    connection: u32,
    signal: Arc<DeviceChangeSignal>,
}

unsafe extern "C" fn on_power_message(
    context: *mut c_void,
    _service: u32,
    message: u32,
    argument: *mut c_void,
) {
    // SAFETY: The registration thread keeps this context live until its
    // run loop exits and deregisters the callback.
    let context = unsafe { &*context.cast::<Context>() };
    match message {
        SYSTEM_WILL_SLEEP | CAN_SYSTEM_SLEEP => {
            if message == SYSTEM_WILL_SLEEP {
                context.signal.raise(DeviceChangeKind::WillSleep);
            }
            // SAFETY: IOKit supplies the acknowledgement token in argument.
            // Fence audio before acknowledging sleep, without vetoing it.
            unsafe { IOAllowPowerChange(context.connection, argument as isize) };
        }
        SYSTEM_HAS_POWERED_ON => context.signal.raise(DeviceChangeKind::DidWake),
        _ => {}
    }
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IORegisterForSystemPower(
        context: *mut c_void,
        port: *mut *mut c_void,
        callback: unsafe extern "C" fn(*mut c_void, u32, u32, *mut c_void),
        notifier: *mut u32,
    ) -> u32;
    fn IOAllowPowerChange(connection: u32, token: isize) -> i32;
    fn IODeregisterForSystemPower(notifier: *mut u32) -> i32;
    fn IONotificationPortGetRunLoopSource(port: *mut c_void) -> *const cf::RunLoopSrc;
    fn IONotificationPortDestroy(port: *mut c_void);
    fn IOServiceClose(connection: u32) -> i32;
}
