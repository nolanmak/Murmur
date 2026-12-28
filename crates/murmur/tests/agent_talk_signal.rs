//! Alone in its own process, because it raises a real signal.
#![cfg(unix)]
use std::{sync::mpsc, time::Duration};

#[test]
fn ctrl_c_asks_the_conversation_to_stop_instead_of_killing_it() {
    let (tx, rx) = mpsc::channel();
    murmur::agent::talk::on_interrupt(move || tx.send(()).unwrap()).unwrap();
    rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::INT).unwrap();
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
}
