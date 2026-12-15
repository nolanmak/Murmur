//! Recipient suggestions (#372 D6): people you've shared with before, the
//! meeting's invitees, and Google contacts, merged and ranked.

use std::ffi::OsString;
#[cfg(unix)]
use std::time::Duration;

use fotw_web::share::{Person, Suggestion, Suggestions};

use crate::release::mail::MailConfig;
#[cfg(unix)]
use crate::release::mail::{resolve_gws, run_group};

/// How long one People call may take.
#[cfg(unix)]
const PEOPLE_TIMEOUT: Duration = Duration::from_secs(5);
/// The most suggestions returned.
pub const MAX_SUGGESTIONS: usize = 10;

/// Google contact lookups. A trait so tests never run `gws`.
pub trait PeopleLookup: Send + Sync {
    /// Contacts matching `query`, or an error code
    /// (`contacts_scope_missing`, `contacts_unavailable`).
    ///
    /// # Errors
    ///
    /// The code.
    fn search(&self, config: &MailConfig, query: &str) -> Result<Vec<Person>, &'static str>;
}

/// The real lookup: Gmail's "other contacts" and saved contacts via `gws`.
#[derive(Debug, Default)]
pub struct GwsPeople;

/// The two People calls, as argv after the program. Confirmed against
/// `gws` 0.22 (#372 Q1): results are `results[].person.emailAddresses[].value`
/// and `names[].displayName`; an empty query is the documented warm-up and
/// returns `{}`.
#[must_use]
pub fn people_argv(query: &str) -> [Vec<OsString>; 2] {
    let params = serde_json::json!({
        "query": query,
        "readMask": "names,emailAddresses",
        "pageSize": 10,
    })
    .to_string();
    let call = |resource: &str, method: &str| {
        vec![
            OsString::from("people"),
            OsString::from(resource),
            OsString::from(method),
            OsString::from("--params"),
            OsString::from(params.clone()),
            OsString::from("--format"),
            OsString::from("json"),
        ]
    };
    [
        call("otherContacts", "search"),
        call("people", "searchContacts"),
    ]
}

/// Parse one People response. `Err` carries the error code.
///
/// # Errors
///
/// `contacts_scope_missing` for a 403 about scopes, else
/// `contacts_unavailable`.
pub fn parse_people(stdout: &[u8]) -> Result<Vec<Person>, &'static str> {
    let v: serde_json::Value =
        serde_json::from_slice(stdout).map_err(|_| "contacts_unavailable")?;
    if let Some(e) = v.get("error") {
        let code = e.get("code").and_then(serde_json::Value::as_i64);
        let text = e.to_string();
        return Err(
            if code == Some(403)
                && (text.contains("insufficientPermissions")
                    || text.contains("ACCESS_TOKEN_SCOPE_INSUFFICIENT")
                    || text.contains("insufficient authentication scopes"))
            {
                "contacts_scope_missing"
            } else {
                "contacts_unavailable"
            },
        );
    }
    let mut out = Vec::new();
    for r in v
        .get("results")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
    {
        let person = &r["person"];
        let name = person["names"]
            .as_array()
            .and_then(|n| n.first())
            .and_then(|n| n["displayName"].as_str())
            .map(str::to_owned)
            .filter(|n| !n.trim().is_empty());
        for e in person["emailAddresses"].as_array().into_iter().flatten() {
            if let Some(addr) = e["value"].as_str() {
                let address = addr.trim().to_lowercase();
                // Google often stores an address as the display name; showing
                // "x@y · x@y" adds nothing.
                let name = name
                    .clone()
                    .filter(|n| !n.trim().eq_ignore_ascii_case(&address));
                out.push(Person { address, name });
            }
        }
    }
    Ok(out)
}

impl PeopleLookup for GwsPeople {
    #[cfg(unix)]
    fn search(&self, config: &MailConfig, query: &str) -> Result<Vec<Person>, &'static str> {
        let program = resolve_gws(config.binary.as_deref()).ok_or("contacts_unavailable")?;
        let mut people = Vec::new();
        let mut first_error = None;
        for argv in people_argv(query) {
            match run_group(&program, &argv, &config.profile_dir, PEOPLE_TIMEOUT) {
                Ok(captured) => match parse_people(&captured.stdout) {
                    Ok(mut found) => people.append(&mut found),
                    Err(code) => {
                        first_error.get_or_insert(code);
                    }
                },
                Err(_) => {
                    first_error.get_or_insert("contacts_unavailable");
                }
            }
        }
        match first_error {
            Some(code) if people.is_empty() => Err(code),
            _ => Ok(people),
        }
    }
    #[cfg(windows)]
    fn search(&self, _: &MailConfig, _: &str) -> Result<Vec<Person>, &'static str> {
        Err("contacts_unavailable")
    }
}

fn matches(p: &Person, q: &str) -> bool {
    q.is_empty()
        || p.address.contains(q)
        || p.name
            .as_deref()
            .is_some_and(|n| n.to_lowercase().contains(q))
}

/// Merge the three sources (D6): rank shared > invitee > google, collapse by
/// lowercase address keeping the higher label and the first non-empty name,
/// drop invalid addresses, cut to [`MAX_SUGGESTIONS`].
#[must_use]
pub fn merge(
    query: &str,
    shared: &[String],
    invitees: &[Person],
    google: &[Person],
) -> Vec<Suggestion> {
    let q = query.trim().to_lowercase();
    let mut out: Vec<Suggestion> = Vec::new();
    let mut add = |address: &str, name: Option<&str>, source: &'static str| {
        let address = address.trim().to_lowercase();
        if !crate::share::send::plain_address(&address) {
            return;
        }
        if let Some(existing) = out.iter_mut().find(|s| s.address == address) {
            if existing.name.is_none() {
                existing.name = name.map(str::to_owned);
            }
            return;
        }
        out.push(Suggestion {
            address,
            name: name.map(str::to_owned),
            source,
        });
    };
    for a in shared {
        if a.contains(&q) {
            add(a, None, "shared");
        }
    }
    for p in invitees.iter().filter(|p| matches(p, &q)) {
        add(&p.address, p.name.as_deref(), "invitee");
    }
    for p in google.iter().filter(|p| matches(p, &q)) {
        add(&p.address, p.name.as_deref(), "google");
    }
    // Names learned from a lower source fill a higher one's gap above; a
    // shared address can also borrow a name from any matching source.
    for s in out.iter_mut().filter(|s| s.name.is_none()) {
        s.name = invitees
            .iter()
            .chain(google)
            .find(|p| p.address == s.address)
            .and_then(|p| p.name.clone());
    }
    out.truncate(MAX_SUGGESTIONS);
    out
}

/// Whether a query is long enough to ask Google (D6).
#[must_use]
pub fn asks_google(query: &str) -> bool {
    query.trim().chars().count() >= 2
}

/// Assemble the reply.
#[must_use]
pub fn suggestions(
    query: &str,
    shared: &[String],
    invitees: &[Person],
    google: Result<Vec<Person>, &'static str>,
) -> Suggestions {
    let (google, google_error) = match google {
        Ok(g) => (g, None),
        Err(code) => (Vec::new(), Some(code.to_owned())),
    };
    Suggestions {
        items: merge(query, shared, invitees, &google),
        google_error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(a: &str, n: Option<&str>) -> Person {
        Person {
            address: a.into(),
            name: n.map(Into::into),
        }
    }

    #[cfg(windows)]
    #[test]
    fn gws_people_refuses_contact_lookup_on_windows() {
        assert_eq!(
            GwsPeople.search(&MailConfig::default(), "example"),
            Err("contacts_unavailable")
        );
    }

    #[test]
    fn sources_rank_shared_then_invitee_then_google() {
        let items = merge(
            "",
            &["bo@ship.ai".into()],
            &[
                person("ana@ship.ai", Some("Ana")),
                person("bo@ship.ai", Some("Bo")),
            ],
            &[
                person("cy@gmail.com", Some("Cy")),
                person("ana@ship.ai", None),
            ],
        );
        let got: Vec<_> = items
            .iter()
            .map(|s| (s.address.as_str(), s.source, s.name.as_deref()))
            .collect();
        assert_eq!(
            got,
            [
                ("bo@ship.ai", "shared", Some("Bo")),
                ("ana@ship.ai", "invitee", Some("Ana")),
                ("cy@gmail.com", "google", Some("Cy")),
            ]
        );
    }

    #[test]
    fn a_query_matches_address_or_name_case_insensitively() {
        let items = merge(
            "ANA",
            &[],
            &[
                person("x@ship.ai", Some("Anaïs")),
                person("bo@ship.ai", None),
            ],
            &[person("ana@gmail.com", None)],
        );
        let got: Vec<_> = items.iter().map(|s| s.address.as_str()).collect();
        assert_eq!(got, ["x@ship.ai", "ana@gmail.com"]);
    }

    #[test]
    fn invalid_addresses_are_dropped_and_the_list_is_capped() {
        let many: Vec<Person> = (0..20)
            .map(|i| person(&format!("p{i}@ship.ai"), None))
            .collect();
        let mut google = many.clone();
        google.push(person("Bad <x@y.z>", None));
        let items = merge("", &[], &[], &google);
        assert_eq!(items.len(), MAX_SUGGESTIONS);
        assert!(items.iter().all(|s| !s.address.contains('<')));
    }

    #[test]
    fn short_queries_do_not_ask_google() {
        assert!(!asks_google(""));
        assert!(!asks_google(" a "));
        assert!(asks_google("an"));
    }

    #[test]
    fn a_google_error_is_reported_and_other_sources_still_answer() {
        let s = suggestions(
            "",
            &["bo@ship.ai".into()],
            &[],
            Err("contacts_scope_missing"),
        );
        assert_eq!(s.items.len(), 1);
        assert_eq!(s.google_error.as_deref(), Some("contacts_scope_missing"));
    }

    #[test]
    fn people_responses_parse_into_addresses_and_names() {
        let ok = br#"{"results":[{"person":{"names":[{"displayName":"Chris C"}],
            "emailAddresses":[{"value":"Chris@Example.com"},{"value":"c2@example.com"}]}},
            {"person":{"emailAddresses":[{"value":"anon@example.com"}]}}]}"#;
        let people = parse_people(ok).unwrap();
        assert_eq!(people.len(), 3);
        assert_eq!(people[0], person("chris@example.com", Some("Chris C")));
        assert_eq!(people[2].name, None);
        assert_eq!(parse_people(b"{}").unwrap(), vec![], "the warm-up answer");
        let echo = br#"{"results":[{"person":{"names":[{"displayName":"Iosif@Example.com"}],
            "emailAddresses":[{"value":"iosif@example.com"}]}}]}"#;
        assert_eq!(
            parse_people(echo).unwrap()[0].name,
            None,
            "a name that is just the address adds nothing"
        );
        let scope = br#"{"error":{"code":403,"message":"Request had insufficient authentication scopes.","reason":"insufficientPermissions"}}"#;
        assert_eq!(parse_people(scope), Err("contacts_scope_missing"));
        assert_eq!(
            parse_people(br#"{"error":{"code":500,"message":"x"}}"#),
            Err("contacts_unavailable")
        );
        assert_eq!(parse_people(b"not json"), Err("contacts_unavailable"));
    }

    #[test]
    fn the_people_argv_names_both_calls() {
        let [other, saved] = people_argv("chr");
        assert_eq!(
            other[..3],
            ["people", "otherContacts", "search"].map(OsString::from)
        );
        assert_eq!(
            saved[..3],
            ["people", "people", "searchContacts"].map(OsString::from)
        );
        let params: serde_json::Value = serde_json::from_str(other[4].to_str().unwrap()).unwrap();
        assert_eq!(params["query"], "chr");
        assert_eq!(params["readMask"], "names,emailAddresses");
    }
}
