//! nolanmak/murmur-deprecated#123: spoken replies queue behind each other and never block the caller.
use murmur::agent::queue::Queue;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

#[test]
fn enqueue_returns_before_playback_finishes() {
    let (release, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let done = Arc::new(AtomicUsize::new(0));
    let d = done.clone();
    let queue = Queue::new(Box::new(move |_, _, _| {
        let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(5));
        d.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }));
    queue.enqueue("A long reply.".into(), None);
    assert_eq!(
        done.load(Ordering::SeqCst),
        0,
        "enqueue waited for playback"
    );
    release.send(()).unwrap();
    queue.idle();
    assert_eq!(done.load(Ordering::SeqCst), 1);
}

#[test]
fn replies_play_in_order_and_never_overlap() {
    let active = Arc::new(AtomicUsize::new(0));
    let overlap = Arc::new(AtomicUsize::new(0));
    let played = Arc::new(Mutex::new(Vec::new()));
    let (a, o, p) = (active.clone(), overlap.clone(), played.clone());
    let queue = Queue::new(Box::new(move |text, speed, _| {
        if a.fetch_add(1, Ordering::SeqCst) > 0 {
            o.fetch_add(1, Ordering::SeqCst);
        }
        std::thread::sleep(Duration::from_millis(20));
        p.lock().unwrap().push((text.to_string(), speed));
        a.fetch_sub(1, Ordering::SeqCst);
        Ok(())
    }));
    for (i, speed) in [(1, None), (2, Some(2.0)), (3, None), (4, Some(0.75))] {
        queue.enqueue(format!("Part {i}."), speed);
    }
    queue.idle();
    assert_eq!(overlap.load(Ordering::SeqCst), 0);
    assert_eq!(
        *played.lock().unwrap(),
        vec![
            ("Part 1.".to_string(), None),
            ("Part 2.".to_string(), Some(2.0)),
            ("Part 3.".to_string(), None),
            ("Part 4.".to_string(), Some(0.75)),
        ]
    );
}

#[test]
fn stop_ends_the_current_reply_and_drops_the_rest() {
    let played = Arc::new(Mutex::new(Vec::new()));
    let started = Arc::new(AtomicUsize::new(0));
    let (p, s) = (played.clone(), started.clone());
    let queue = Queue::new(Box::new(move |text, _, playback| {
        s.fetch_add(1, Ordering::SeqCst);
        if text == "First." {
            // Plays until stopped.
            while !playback.stopped() {
                std::thread::sleep(Duration::from_millis(5));
            }
            p.lock().unwrap().push(format!("{text} (stopped)"));
            return Err("Speech stopped".into());
        }
        p.lock().unwrap().push(text.to_string());
        Ok(())
    }));
    queue.enqueue("First.".into(), None);
    queue.enqueue("Second.".into(), None);
    queue.enqueue("Third.".into(), None);
    while started.load(Ordering::SeqCst) == 0 {
        std::thread::sleep(Duration::from_millis(5));
    }
    queue.stop();
    queue.enqueue("After stop.".into(), None);
    queue.idle();
    assert_eq!(
        *played.lock().unwrap(),
        vec!["First. (stopped)".to_string(), "After stop.".into()]
    );
}

#[test]
fn a_failed_reply_does_not_block_the_next() {
    let played = Arc::new(Mutex::new(Vec::new()));
    let p = played.clone();
    let queue = Queue::new(Box::new(move |text, _, _| {
        if text == "Bad." {
            return Err("Audio playback failed".into());
        }
        p.lock().unwrap().push(text.to_string());
        Ok(())
    }));
    queue.enqueue("Bad.".into(), None);
    queue.enqueue("Good.".into(), None);
    queue.idle();
    assert_eq!(*played.lock().unwrap(), vec!["Good.".to_string()]);
}

#[test]
fn a_panicking_reply_does_not_stall_the_queue() {
    let played = Arc::new(Mutex::new(Vec::new()));
    let p = played.clone();
    let queue = Queue::new(Box::new(move |text, _, _| {
        if text == "Boom." {
            panic!("speech backend panicked");
        }
        p.lock().unwrap().push(text.to_string());
        Ok(())
    }));
    queue.enqueue("Boom.".into(), None);
    queue.enqueue("Next.".into(), None);
    queue.idle();
    assert_eq!(*played.lock().unwrap(), vec!["Next.".to_string()]);
}
