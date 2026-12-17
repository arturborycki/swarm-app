use serde_json::json;

use super::*;

#[test]
fn a_panel_is_read_and_kept_within_limits() {
    let (name, panel) = parse(&json!({
        "name": "agents", "title": "Agents\u{1b}[31m",
        "items": [{ "id": "1", "text": "a\nb", "detail": "  ", "color": "red", "session": "01", "buttons": [{ "id": "ok", "label": "Approve" }, { "id": "r", "label": "Reply…", "input": "To a\nb" }] }],
    }))
    .unwrap();
    let panel = panel.unwrap();
    assert_eq!(name, "agents");
    assert!(!panel.title.contains('\u{1b}'));
    assert_eq!((panel.items[0].text.as_str(), &panel.items[0].detail), ("a b", &None));
    assert_eq!(panel.items[0].buttons, vec![
        Button { id: "ok".into(), label: "Approve".into(), input: None },
        Button { id: "r".into(), label: "Reply…".into(), input: Some("To a b".into()) },
    ]);

    let many: Vec<_> = (0..500).map(|i| json!({ "id": i.to_string(), "text": "x".repeat(900) })).collect();
    let panel = parse(&json!({ "name": "n", "title": "t", "items": many })).unwrap().1.unwrap();
    assert_eq!((panel.items.len(), panel.items[0].text.chars().count()), (MAX_ITEMS, 200));

    assert_eq!(parse(&json!({ "name": "agents" })).unwrap(), ("agents".into(), None));
    assert!(parse(&json!({ "title": "t" })).is_err());
    assert!(parse(&json!({ "name": "n", "title": "t", "items": [{ "text": "no id" }] })).is_err());
}

#[test]
fn panels_come_and_go() {
    let here = Some("panels-test".to_string());
    assert!(set(here.clone(), "a".into(), Some(Panel::default())));
    assert!(!set(here.clone(), "a".into(), Some(Panel::default())), "an update isn't new");
    assert!(any());
    set(here.clone(), "a".into(), None);
    assert!(set(here.clone(), "a".into(), Some(Panel::default())));
    set(here, "a".into(), None);
}
