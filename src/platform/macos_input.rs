//! Prepare macOS input and observe device changes for a capture attempt.
use crate::capture::{InputPreparation, PreparedInput};
use fotw_audio::{
    AudioPlatform, DeviceId, FormatRequest, Permission, PermissionState,
    device_change::DeviceChangeSignal, platform::macos::MacOsPlatform,
};
use std::sync::Arc;

pub(crate) async fn microphone_permission() -> Result<(), String> {
    let platform = MacOsPlatform::new();
    let permission = match platform.permission(Permission::Microphone) {
        PermissionState::NotDetermined => platform.request_permission(Permission::Microphone).await,
        state => state,
    };
    if permission != PermissionState::Granted {
        return Err("Allow microphone access in System Settings to start the voice loop".into());
    }
    Ok(())
}

pub(crate) fn input(changes: Arc<DeviceChangeSignal>) -> InputPreparation {
    InputPreparation::new(move || {
        let platform = MacOsPlatform::new();
        let watcher = platform
            .watch_devices(changes)
            .map_err(|_| "Cannot monitor microphone changes; try again")?;
        let tap = platform
            .open_mic(&DeviceId::new("default"), FormatRequest::any())
            .map_err(|_| "No microphone available")?;
        Ok(PreparedInput::watched(tap, watcher))
    })
}
