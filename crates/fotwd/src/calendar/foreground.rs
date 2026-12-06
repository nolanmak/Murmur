//! Read conference evidence from the detected foreground application's focused
//! web area when Accessibility access already exists.

use cidre::{ax, cf};
use objc2_app_kit::NSWorkspace;

pub(crate) fn foreground_conference_url(
    snapshot: &fotw_audio::activity::ActivitySnapshot,
) -> Option<(String, String)> {
    let foreground = NSWorkspace::sharedWorkspace().frontmostApplication()?;
    let bundle = foreground.bundleIdentifier()?.to_string();
    let detected = crate::detect::catalog::APPS
        .iter()
        .find(|app| app.matches(&bundle))?;
    if !ax::is_process_trusted()
        || !snapshot.clients.iter().any(|client| {
            client.is_active()
                && client
                    .bundle_id
                    .as_deref()
                    .is_some_and(|id| detected.matches(id))
        })
    {
        return None;
    }
    let app = ax::UiElement::with_app_pid(foreground.processIdentifier());
    app.set_messaging_timeout_secs(0.05).ok()?;
    let mut element = app.focused_ui_element().ok()?;
    for _ in 0..12 {
        if element.role().ok()?.to_string() == "AXWebArea"
            && let Ok(value) = element.attr_value(ax::attr::url())
            && value.get_type_id() == cf::Url::type_id()
        {
            // SAFETY: the CF type ID checked above establishes the retained type.
            let url: cidre::arc::R<cf::Url> = unsafe { cf::Type::retain(&value) };
            let url = super::parsed_join_url(&url.cf_string().to_string())?;
            let host = url.host_str()?;
            if matches!(
                host,
                "meet.google.com" | "teams.microsoft.com" | "teams.live.com"
            ) || ["zoom.us", "zoomgov.com", "webex.com"]
                .iter()
                .any(|domain| {
                    host == *domain
                        || host
                            .strip_suffix(domain)
                            .is_some_and(|label| label.ends_with('.'))
                })
            {
                return Some((detected.key.to_owned(), url.into()));
            }
        }
        element = element.parent().ok()?;
    }
    None
}
