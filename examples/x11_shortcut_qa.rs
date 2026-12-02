//! Native X11 shortcut probe with no microphone, transcription or insertion.
#[cfg(target_os = "linux")]
fn main() {
    use murmur::core::{Dictation, Phase};
    use murmur::platform::x11_shortcut::Adapter;
    use murmur::space_hotkey::Command;
    use std::cell::RefCell;
    use std::io::{self, BufRead};
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::Duration;

    let state = RefCell::new(Dictation::default());
    let apply = |source, command| {
        let mut state = state.borrow_mut();
        let changed = match command {
            Command::Start => state.start_manual(),
            Command::Finish if state.stop() => {
                state.finish();
                true
            }
            Command::Finish => false,
            Command::Cancel => state.cancel(),
        };
        if changed {
            println!("{source} {command:?}");
        }
        changed
    };
    let mut adapter = match Adapter::connect(|command| {
        apply("shortcut", command);
    }) {
        Ok(adapter) => Some(adapter),
        Err(error) => {
            eprintln!("{error}");
            None
        }
    };
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            if send.send(line).is_err() {
                break;
            }
        }
    });
    eprintln!("Probe ready. Manual commands are start, stop, cancel and quit.");
    loop {
        match receive.recv_timeout(Duration::from_millis(10)) {
            Ok(line) => {
                let command = match line.trim() {
                    "start" => Command::Start,
                    "stop" => Command::Finish,
                    "cancel" => Command::Cancel,
                    "quit" => break,
                    _ => continue,
                };
                if apply("manual", command)
                    && let Some(listener) = &mut adapter
                {
                    listener.disarm();
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
        let busy = state.borrow().phase != Phase::Idle;
        if let Some(listener) = &mut adapter
            && let Err(error) = listener.poll(busy)
        {
            eprintln!("{error}");
            adapter = None;
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("This probe requires a Linux X11 session.");
}
