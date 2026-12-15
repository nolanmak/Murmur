//! Extract supported conference links from local calendar text.

use std::sync::LazyLock;

use regex::Regex;
use reqwest::Url;

/// The provider identified by a conference link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    /// Zoom, including vanity hosts and Zoom for Government.
    Zoom,
    /// Google Meet.
    GoogleMeet,
    /// Microsoft Teams, including personal meetings.
    Teams,
    /// Cisco Webex.
    Webex,
    /// Slack huddles.
    Slack,
    /// Around.
    Around,
    /// Whereby.
    Whereby,
    /// Discord invites and channel links.
    Discord,
}

/// A recognized conference link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conference {
    /// The conference provider.
    pub service: Service,
    /// The join URL, including parameters needed to join.
    pub join_url: String,
}

static URLS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)https?://[^\s<>"'‘’“”]+"#).unwrap());

static DISCORD_INVITE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^/[a-z0-9_-]+/?$").unwrap());

static PATHS: LazyLock<[(Service, Regex); 8]> = LazyLock::new(|| {
    [
        (Service::Zoom, r"^/(?:(?:j|w)/[0-9]+|my/[a-z0-9._-]+)/?$"),
        (Service::GoogleMeet, r"^/(?:[a-z]{3}-[a-z]{4}-[a-z]{3}|lookup/[a-z0-9_-]+)/?$"),
        (Service::Teams, r"^/(?:l/meetup-join/[^/]+(?:/[0-9]+)?|meet/[0-9]+|l/invite/[a-z0-9_-]+)/?$"),
        (Service::Webex, r"^/(?:meet/[^/]+|join/[^/]+|(?:[^/]+/)?j\.php|wbxmjs/joinservice/sites/[^/]+/meeting/[^/]+/.+|webappng/sites/[^/]+/meeting/info/[^/]+|weblink/join/[^/]+)/?$"),
        (Service::Slack, r"^/huddle/T[a-z0-9]+/[CDG][a-z0-9]+/?$"),
        (Service::Around, r"^/r/[a-z0-9_-]+/?$"),
        (Service::Whereby, r"^/[a-z0-9][a-z0-9_-]*/?$"),
        (Service::Discord, r"^/(?:invite/[a-z0-9_-]+|channels/(?:@me|[0-9]+)/[0-9]+)/?$"),
    ]
    .map(|(service, path)| (service, Regex::new(&format!("(?i){path}")).unwrap()))
});

fn on_domain(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

/// Identify a conference provider from a parsed HTTPS URL.
pub(crate) fn service(url: &Url) -> Option<Service> {
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    let host = url.host_str()?;
    let path = url.path();
    if host == "discord.gg" {
        return DISCORD_INVITE.is_match(path).then_some(Service::Discord);
    }
    let provider = match host {
        "meet.google.com" => Service::GoogleMeet,
        "teams.microsoft.com" | "teams.live.com" => Service::Teams,
        "app.slack.com" => Service::Slack,
        "around.co" | "www.around.co" => Service::Around,
        "discord.com" | "discordapp.com" => Service::Discord,
        host if on_domain(host, "zoom.us") || on_domain(host, "zoomgov.com") => Service::Zoom,
        host if on_domain(host, "webex.com") => Service::Webex,
        host if on_domain(host, "whereby.com") => Service::Whereby,
        _ => return None,
    };
    if provider == Service::Whereby
        && matches!(
            path.trim_matches('/').to_ascii_lowercase().as_str(),
            "about"
                | "blog"
                | "business"
                | "careers"
                | "contact"
                | "developers"
                | "embedded"
                | "features"
                | "help"
                | "information"
                | "login"
                | "logout"
                | "meeting"
                | "meetings"
                | "pricing"
                | "privacy"
                | "security"
                | "signup"
                | "terms"
        )
    {
        return None;
    }
    if provider == Service::Webex
        && path.to_ascii_lowercase().ends_with("/j.php")
        && !url.query_pairs().any(|(key, value)| {
            !value.is_empty()
                && ["mtid", "confid", "meetingnumber"]
                    .iter()
                    .any(|id| key.eq_ignore_ascii_case(id))
        })
    {
        return None;
    }
    if host == "teams.microsoft.com" && path.to_ascii_lowercase().starts_with("/l/invite/") {
        return None;
    }
    PATHS
        .iter()
        .any(|(candidate, regex)| *candidate == provider && regex.is_match(path))
        .then_some(provider)
}

fn extract_field(field: &str) -> Option<Conference> {
    URLS.find_iter(field).find_map(|matched| {
        // An invite may quote a link or embed it in markup. Avoid recognizing
        // the suffix of an identifier or a URL embedded inside another URL.
        if field[..matched.start()]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '/' | '@' | '+' | '-' | '.'))
        {
            return None;
        }
        let raw = matched
            .as_str()
            .trim_end_matches(['.', ',', ';', '!', '?', ':', ')', ']', '}']);
        if raw.contains('\\') {
            return None;
        }
        let raw = raw.replace("&amp;", "&");
        let url = Url::parse(&raw).ok()?;
        Some(Conference {
            service: service(&url)?,
            join_url: url.into(),
        })
    })
}

/// Extract the first recognized join URL from location, then notes, then URL.
#[must_use]
pub fn extract(
    location: Option<&str>,
    notes: Option<&str>,
    url: Option<&str>,
) -> Option<Conference> {
    [location, notes, url]
        .into_iter()
        .flatten()
        .find_map(extract_field)
}
