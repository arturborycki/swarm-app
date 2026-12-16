use super::*;

fn rules(quiet: Option<&str>, unfocused: bool, digest: bool) -> Rules {
    Rules { quiet: quiet.and_then(span), unfocused, digest }
}

#[test]
fn quiet_hours_cross_midnight() {
    let r = rules(Some("22:00-08:00"), false, false);
    let at = |h: u32, about| r.verdict(about, h * 60);
    assert_eq!(at(23, About::default()), Verdict::Hold);
    assert_eq!(at(7, About { needs_user: true, ..Default::default() }), Verdict::Hold);
    assert_eq!(at(8, About::default()), Verdict::Show);
    assert_eq!(at(23, About { urgent: true, ..Default::default() }), Verdict::Show);
    assert_eq!(span("25:00-08:00"), None);
    assert_eq!(span("08:00-08:00"), None);
}

#[test]
fn only_what_is_out_of_sight_or_needs_you() {
    let seen = About { on_screen: true, ..Default::default() };
    assert_eq!(rules(None, true, false).verdict(seen, 0), Verdict::Drop);
    assert_eq!(rules(None, false, false).verdict(seen, 0), Verdict::Show);
    let away = About { away: true, ..Default::default() };
    let digest = rules(None, false, true);
    assert_eq!(digest.verdict(away, 0), Verdict::Hold);
    assert_eq!(digest.verdict(About { needs_user: true, ..away }, 0), Verdict::Show);
    assert_eq!(digest.verdict(About::default(), 0), Verdict::Show);
}

#[test]
fn held_ones_become_one_summary() {
    assert_eq!(summary(&[]), None);
    let held: Vec<String> = (1..=6).map(|n| format!("job {n} finished")).collect();
    let (title, body) = summary(&held).unwrap();
    assert_eq!(title, "While you were away: 6 notifications");
    assert_eq!(body, "job 6 finished\njob 5 finished\njob 4 finished\njob 3 finished\nand 2 more");
}
