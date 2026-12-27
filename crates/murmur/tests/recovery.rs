use murmur::core::{CompletionEffect, Dictation};
use murmur::recovery::{History, RETENTION_SECONDS, Storage, copy_selected};

#[derive(Default)]
struct Memory(Option<Vec<u8>>, bool);

impl Storage for Memory {
    fn read(&self) -> std::io::Result<Option<Vec<u8>>> {
        Ok(self.0.clone())
    }
    fn replace(&mut self, bytes: Option<&[u8]>) -> std::io::Result<()> {
        if self.1 {
            return Err(std::io::Error::other("interrupted replacement"));
        }
        self.0 = bytes.map(<[u8]>::to_vec);
        Ok(())
    }
}

#[test]
fn only_accepted_final_transcripts_can_enter_opt_in_history() {
    let mut history = History::new(Memory::default(), [7; 32]);
    let mut dictation = Dictation::default();
    assert!(dictation.start_manual());
    assert!(dictation.stop());
    let id = dictation.generation();
    let done = dictation.complete(id, Ok("while disabled".into()));
    history.record(100, done.as_ref()).unwrap();
    assert!(history.into_storage().0.is_none());

    let mut history = History::new(Memory::default(), [7; 32]);
    history.enable(100).unwrap();
    assert!(dictation.start_manual());
    assert!(dictation.stop());
    let id = dictation.generation();
    assert!(dictation.cancel());
    let late = dictation.complete(id, Ok("cancelled speech".into()));
    history.record(101, late.as_ref()).unwrap();
    assert!(history.entries(101).unwrap().is_empty());
    assert!(dictation.start_manual());
    assert!(dictation.stop());
    let done = dictation.complete(dictation.generation(), Ok("accepted final".into()));
    history.record(102, done.as_ref()).unwrap();
    assert_eq!(history.entries(102).unwrap(), ["accepted final"]);
}

#[test]
fn crash_recovery_only_restores_committed_encrypted_text_and_expires_at_boundary() {
    let mut history = History::new(Memory::default(), [7; 32]);
    history.enable(100).unwrap();
    let done = CompletionEffect::Transcript("synthetic completed speech".into());
    history.record(100, Some(&done)).unwrap();
    let disk = history.into_storage();
    assert!(
        !disk
            .0
            .as_ref()
            .unwrap()
            .windows(9)
            .any(|part| part == b"synthetic")
    );

    let mut wrong_key = History::new(Memory(disk.0.clone(), false), [8; 32]);
    assert!(wrong_key.entries(101).is_err());

    let mut tampered = disk.0.clone().unwrap();
    *tampered.last_mut().unwrap() ^= 1;
    let mut altered = History::new(Memory(Some(tampered), false), [7; 32]);
    assert!(altered.entries(101).is_err());

    let mut recovered = History::new(disk, [7; 32]);
    assert_eq!(
        recovered.entries(100 + RETENTION_SECONDS - 1).unwrap(),
        ["synthetic completed speech"]
    );
    assert!(
        recovered
            .entries(100 + RETENTION_SECONDS)
            .unwrap()
            .is_empty()
    );
    assert!(
        recovered.entries(101).unwrap().is_empty(),
        "expiry must be committed"
    );
    recovered.disable().unwrap();
    assert!(recovered.into_storage().0.is_none());
}

#[derive(Default)]
struct Board(String);
impl murmur::local_delivery::CopyBoard for Board {
    fn overwrite_with_text(
        &mut self,
        value: &str,
    ) -> Result<(), murmur::local_delivery::CopyFailure> {
        self.0 = value.into();
        Ok(())
    }
}

#[test]
fn retry_copies_only_the_explicit_selection_even_after_a_new_transcript_arrives() {
    let transcripts = [
        "original target went stale",
        "new target has a newer transcript",
    ];
    let mut board = Board::default();
    copy_selected(&mut board, false, &transcripts, None).unwrap();
    copy_selected(&mut board, false, &transcripts, Some(2)).unwrap();
    assert!(board.0.is_empty());
    assert!(copy_selected(&mut board, true, &transcripts, Some(0)).is_err());
    assert!(board.0.is_empty());
    copy_selected(&mut board, false, &transcripts, Some(0)).unwrap();
    assert_eq!(board.0, transcripts[0]);
}

#[test]
fn interrupted_write_recovers_the_previous_commit() {
    let mut history = History::new(Memory::default(), [7; 32]);
    history.enable(100).unwrap();
    history
        .record(100, Some(&CompletionEffect::Transcript("committed".into())))
        .unwrap();
    let mut disk = history.into_storage();
    disk.1 = true;
    let mut writing = History::new(disk, [7; 32]);
    assert!(
        writing
            .record(
                101,
                Some(&CompletionEffect::Transcript("interrupted".into()))
            )
            .is_err()
    );
    let mut reopened = History::new(writing.into_storage(), [7; 32]);
    assert_eq!(reopened.entries(102).unwrap(), ["committed"]);
}
