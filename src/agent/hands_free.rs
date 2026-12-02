//! Opt-in terminal loop. The microphone is closed while Codex replies.
use super::{
    codex::{self, Codex},
    queue::Queue,
    reply::Reply,
    speech::Voicebox,
};
use crate::{
    capture::{self, MicrophoneStartup},
    cleanup_config::NetworkPolicy,
    platform::macos_input,
    speech::Settings,
    vocabulary::{Profile, ProfileFile},
};
use serde_json::json;
use std::{
    io::{self, BufRead, IsTerminal},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc;

enum Control {
    BargeIn,
    Quit,
}

pub(super) async fn run(path: &Path, thread: &str) -> Result<(), String> {
    if !io::stdin().is_terminal() {
        return Err("The voice loop needs a terminal for Enter and q controls".into());
    }
    check_policy()?;
    let mut client = Codex::connect(path).await?;
    let resumed = client
        .request(
            "thread/resume",
            json!({"threadId": thread, "excludeTurns": true}),
        )
        .await?;
    if resumed["thread"]["id"].as_str() != Some(thread) {
        return Err("Codex did not open the selected session".into());
    }

    macos_input::microphone_permission().await?;
    let (sender, mut controls) = mpsc::channel(8);
    std::thread::Builder::new()
        .name("agent-voice-controls".into())
        .spawn(move || {
            for line in io::stdin().lock().lines().map_while(Result::ok) {
                let control = match line.trim() {
                    "" => Control::BargeIn,
                    "q" => Control::Quit,
                    _ => continue,
                };
                let quit = matches!(control, Control::Quit);
                if sender.blocking_send(control).is_err() || quit {
                    break;
                }
            }
        })
        .map_err(|_| "Cannot start terminal controls")?;

    let voice = Voicebox::system();
    let speech = Queue::new(Box::new(move |text, speed, playback| {
        voice
            .speak_with(text, speed, playback)
            .map(|_| ())
            .inspect_err(|_| {
                eprintln!("Could not play a voice reply");
            })
    }));
    println!("Voice session {thread}. Press Enter to interrupt speech, or q then Enter to quit.");
    let result = conversation(path, thread, &mut client, &mut controls, &speech).await;
    speech.stop();
    speech.idle();
    result
}

async fn conversation(
    path: &Path,
    thread: &str,
    client: &mut Codex,
    controls: &mut mpsc::Receiver<Control>,
    speech: &Queue,
) -> Result<(), String> {
    let startup = MicrophoneStartup::default();
    loop {
        check_policy()?;
        let Some(text) = listen(client, controls, startup.clone()).await? else {
            return Ok(());
        };
        if text.is_empty() {
            continue;
        }

        check_policy()?;
        println!("Sending to Codex…");
        let send = codex::queue(path, thread, &text);
        tokio::pin!(send);
        loop {
            tokio::select! {
                biased;
                control = controls.recv() => if quitting(control) { return Ok(()); },
                result = &mut send => { result?; break; }
            }
        }

        println!("Waiting for the reply…");
        let mut reply = Reply::new(thread, &text);
        let deadline = tokio::time::sleep(Duration::from_secs(600));
        tokio::pin!(deadline);
        let mut said_something = false;
        loop {
            tokio::select! {
                biased;
                control = controls.recv() => {
                    if quitting(control) {
                        return Ok(());
                    }
                    if said_something {
                        speech.stop();
                        break;
                    }
                }
                _ = &mut deadline => return Err("Timed out waiting for the queued Codex turn".into()),
                event = client.receive() => {
                    if let Some(success) = reply.observe(&event?, |sentence| {
                        if !said_something {
                            println!("Speaking…");
                            said_something = true;
                        }
                        speech.enqueue(sentence, None);
                    }) {
                        if !success {
                            speech.stop();
                            eprintln!("The Codex turn ended early.");
                        }
                        break;
                    }
                }
            }
        }

        // Wait for the player to release audio before reopening the microphone.
        let mut drain = tokio::time::interval(Duration::from_millis(25));
        while !speech.is_idle() {
            tokio::select! {
                biased;
                control = controls.recv() => {
                    if quitting(control) {
                        return Ok(());
                    }
                    speech.stop();
                }
                _ = drain.tick() => {}
                event = client.receive() => { event?; }
            }
        }
    }
}

async fn listen(
    client: &mut Codex,
    controls: &mut mpsc::Receiver<Control>,
    startup: MicrophoneStartup,
) -> Result<Option<String>, String> {
    let settings = Settings::load(&Settings::path()?)?;
    let provider = settings.capture_provider(crate::config::load)?;
    let profile = Profile::load(&Profile::path()?)?;
    let changes = fotw_audio::device_change::DeviceChangeSignal::new();
    let control = Arc::new(AtomicU8::new(0));
    let receiving = Arc::new(AtomicBool::new(false));
    let mut readiness = tokio::time::interval(Duration::from_millis(25));
    let mut announced = false;
    let capture = capture::run_provider_with_preparation(
        macos_input::input(changes.clone()).with_end_of_turn(),
        provider,
        control.clone(),
        receiving.clone(),
        Default::default(),
        startup,
        changes,
        profile,
    );
    tokio::pin!(capture);
    loop {
        let disconnect = tokio::select! {
            biased;
            input = controls.recv() => {
                if !quitting(input) {
                    continue;
                }
                None
            }
            result = &mut capture => return result.map(|text| Some(text.trim().to_owned())),
            _ = readiness.tick(), if !announced => {
                if receiving.load(Ordering::Acquire) {
                    println!("Listening…");
                    announced = true;
                }
                continue;
            }
            event = client.receive() => match event {
                Ok(_) => continue,
                Err(error) => Some(error),
            }
        };
        control.store(2, Ordering::Release);
        let _ = capture.await;
        return match disconnect {
            Some(error) => Err(error),
            None => Ok(None),
        };
    }
}

fn quitting(input: Option<Control>) -> bool {
    matches!(input, Some(Control::Quit) | None)
}

fn check_policy() -> Result<(), String> {
    if NetworkPolicy::load(&NetworkPolicy::path()?)?.offline_all {
        return Err("Offline-all blocks forwarding voice prompts to Codex".into());
    }
    Ok(())
}
