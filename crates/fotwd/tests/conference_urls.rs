//! Representative invite formats with synthetic meeting IDs and invite text.

use fotwd::calendar::conference::{Service, extract};

#[test]
fn invite_fixtures() {
    for line in include_str!("fixtures/conference_invites.tsv").lines() {
        let mut fields = line.splitn(3, '\t');
        let service = fields.next().unwrap();
        let expected = fields.next().unwrap();
        let body = fields.next().unwrap().replace("\\n", "\n");
        let found = extract(None, Some(&body), None);
        if service == "-" {
            assert_eq!(found, None, "{body}");
        } else {
            let found = found.unwrap_or_else(|| panic!("missing conference in {body}"));
            assert_eq!(format!("{:?}", found.service), service, "{body}");
            assert_eq!(found.join_url, expected, "{body}");
        }
    }
}

#[test]
fn fields_are_considered_in_priority_order() {
    let zoom = "https://zoom.us/j/123456789";
    let meet = "https://meet.google.com/abc-defg-hij";
    let webex = "https://example.webex.com/meet/person";
    let pick = |location, notes, url| extract(location, notes, url).map(|c| c.service);
    assert_eq!(
        pick(Some(zoom), Some(meet), Some(webex)),
        Some(Service::Zoom)
    );
    assert_eq!(
        pick(Some("Room 2"), Some(meet), Some(webex)),
        Some(Service::GoogleMeet)
    );
    assert_eq!(
        pick(None, Some("See agenda"), Some(webex)),
        Some(Service::Webex)
    );
}
