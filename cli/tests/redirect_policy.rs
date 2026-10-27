//! restact#588 (T6 review round 3, decision 2): the redirect policy's wiring is a pure function,
//! so the closure handed to reqwest is only a call to it and the chain rules are pinned here.
//!
//! Expected signature in `restact::host`:
//!
//! ```ignore
//! pub enum RedirectDecision { Follow, Stop, Error(String) }
//! pub fn redirect_decision(previous: &[reqwest::Url], next: &reqwest::Url) -> RedirectDecision
//! ```
//!
//! `previous` is every URL visited so far, the original request first, as reqwest's
//! `Attempt::previous()` reports it; `next` is the redirect target.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use reqwest::Url;
use restact::host::{redirect_decision, RedirectDecision};

fn u(s: &str) -> Url {
    Url::parse(s).unwrap()
}

fn chain(urls: &[&str]) -> Vec<Url> {
    urls.iter().map(|s| u(s)).collect()
}

#[test]
fn http_to_https_to_http_stops_on_the_hop_down() {
    let seen = chain(&["http://a.example/1", "https://a.example/2"]);
    assert!(matches!(
        redirect_decision(&seen, &u("http://a.example/3")),
        RedirectDecision::Stop
    ));
}

#[test]
fn https_to_http_stops_at_the_first_hop() {
    let seen = chain(&["https://a.example/1"]);
    assert!(matches!(
        redirect_decision(&seen, &u("http://a.example/2")),
        RedirectDecision::Stop
    ));
}

#[test]
fn http_to_http_follows() {
    let seen = chain(&["http://a.example/1"]);
    assert!(matches!(
        redirect_decision(&seen, &u("http://b.example/2")),
        RedirectDecision::Follow
    ));
}

#[test]
fn https_to_https_follows() {
    let seen = chain(&["https://a.example/1"]);
    assert!(matches!(
        redirect_decision(&seen, &u("https://b.example/2")),
        RedirectDecision::Follow
    ));
}

#[test]
fn more_than_five_hops_is_an_error() {
    // Five redirects already followed: six URLs visited. The sixth redirect is one too many.
    let urls: Vec<String> = (0..6).map(|i| format!("http://a.example/{i}")).collect();
    let seen: Vec<Url> = urls.iter().map(|s| u(s)).collect();
    assert!(matches!(
        redirect_decision(&seen, &u("http://a.example/6")),
        RedirectDecision::Error(_)
    ));
    // Five visited URLs (four redirects followed) still follow.
    let seen = &seen[..5];
    assert!(matches!(
        redirect_decision(seen, &u("http://a.example/5")),
        RedirectDecision::Follow
    ));
}

#[test]
fn the_hop_limit_wins_over_a_downgrade() {
    let urls: Vec<String> = (0..6).map(|i| format!("https://a.example/{i}")).collect();
    let seen: Vec<Url> = urls.iter().map(|s| u(s)).collect();
    assert!(matches!(
        redirect_decision(&seen, &u("http://a.example/6")),
        RedirectDecision::Error(_)
    ));
}

#[test]
fn http_to_https_is_a_named_error() {
    let seen = chain(&["http://a.example/1"]);
    match redirect_decision(&seen, &u("https://a.example/2")) {
        RedirectDecision::Error(m) => {
            assert!(m.contains("https://a.example"), "{m}");
            assert!(m.contains("configure the https URL"), "{m}");
        }
        other => panic!("expected an error, got {other:?}"),
    }
}
