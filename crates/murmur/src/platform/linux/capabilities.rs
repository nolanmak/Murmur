//! Portable observations at the Linux desktop adapter boundary.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Session {
    X11,
    Wayland,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayProbe {
    Missing,
    Failed,
    Connected(Session),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Probe {
    Ready,
    Missing,
    Failed,
    Denied,
    #[default]
    Unsupported,
}

impl Probe {
    pub fn is_ready(self) -> bool {
        self == Self::Ready
    }
}

#[derive(Default)]
pub struct Probes {
    pub bus: Probe,
    pub audio: Probe,
    pub shortcut: Probe,
    pub insertion: Probe,
    pub clipboard: Probe,
    pub indicator: Probe,
}

pub struct Capabilities {
    pub session: Session,
    pub bus: Probe,
    pub audio: Probe,
    pub shortcut: Probe,
    pub insertion: Probe,
    pub clipboard: Probe,
    pub indicator: Probe,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupError {
    Headless,
    DisplayUnavailable,
}

pub fn detect(
    display: DisplayProbe,
    probe: impl FnOnce() -> Probes,
) -> Result<Capabilities, StartupError> {
    let session = match display {
        DisplayProbe::Missing => return Err(StartupError::Headless),
        DisplayProbe::Failed => return Err(StartupError::DisplayUnavailable),
        DisplayProbe::Connected(session) => session,
    };
    let Probes {
        bus,
        audio,
        shortcut,
        insertion,
        clipboard,
        indicator,
    } = probe();
    Ok(Capabilities {
        session,
        bus,
        audio,
        shortcut,
        insertion,
        clipboard,
        indicator,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gates_startup_on_a_working_graphical_backend() {
        for (display, expected) in [
            (DisplayProbe::Missing, Err(StartupError::Headless)),
            (DisplayProbe::Failed, Err(StartupError::DisplayUnavailable)),
            (DisplayProbe::Connected(Session::X11), Ok(Session::X11)),
            (
                DisplayProbe::Connected(Session::Wayland),
                Ok(Session::Wayland),
            ),
        ] {
            let result = detect(display, || {
                assert!(
                    expected.is_ok(),
                    "headless startup probed desktop capabilities"
                );
                Probes::default()
            });
            assert_eq!(result.map(|caps| caps.session), expected);
        }
    }

    #[test]
    fn failed_probes_keep_only_independent_capabilities_ready() {
        for (bus, audio, shortcut, insertion, clipboard, indicator) in [
            (
                Probe::Missing,
                Probe::Ready,
                Probe::Unsupported,
                Probe::Unsupported,
                Probe::Ready,
                Probe::Ready,
            ),
            (
                Probe::Failed,
                Probe::Ready,
                Probe::Denied,
                Probe::Failed,
                Probe::Ready,
                Probe::Ready,
            ),
            (
                Probe::Ready,
                Probe::Failed,
                Probe::Denied,
                Probe::Unsupported,
                Probe::Failed,
                Probe::Ready,
            ),
            (
                Probe::Ready,
                Probe::Ready,
                Probe::Unsupported,
                Probe::Unsupported,
                Probe::Ready,
                Probe::Failed,
            ),
        ] {
            let caps = detect(DisplayProbe::Connected(Session::Wayland), || Probes {
                bus,
                audio,
                shortcut,
                insertion,
                clipboard,
                indicator,
            })
            .unwrap();
            assert_eq!(caps.bus, bus);
            assert_eq!(caps.audio.is_ready(), audio == Probe::Ready);
            assert_eq!(caps.shortcut, shortcut);
            assert!(!caps.shortcut.is_ready());
            assert_eq!(caps.insertion, insertion);
            assert!(!caps.insertion.is_ready());
            assert_eq!(caps.clipboard.is_ready(), clipboard == Probe::Ready);
            assert_eq!(caps.indicator.is_ready(), indicator == Probe::Ready);
        }
    }
}
