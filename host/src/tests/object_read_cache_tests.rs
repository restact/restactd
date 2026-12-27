use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::auth::TrustedHeaders;
use crate::store::MemStore;
use crate::tests::grants_tests::{token, SECRET};
use crate::tests::http_tests::mk_state;
use crate::wasm_exec::WasmtimeExecutor;

const IDENTITY_HEADER: &str = "x-forwarded-user";

/// How a signed-in caller says who it is.
#[derive(Clone, Copy, Debug)]
enum Mode {
    Bearer,
    Trusted,
}

struct Site {
    mode: Mode,
    st: Arc<AppState>,
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
}

impl Site {
    fn new(mode: Mode) -> Self {
        let store = Arc::new(MemStore::new());
        let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        let (jwt, trusted) = match mode {
            Mode::Bearer => (Some(SECRET.to_vec()), TrustedHeaders::default()),
            Mode::Trusted => {
                (None, TrustedHeaders { subject_header: Some(IDENTITY_HEADER.into()), ..Default::default() })
            }
        };
        let st = mk_state(Arc::new(exec), jwt, trusted);
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        Site { mode, st: Arc::new(st) }
    }

    async fn ask(
        &self,
        method: &str,
        uri: &str,
        who: Option<&str>,
        fields: &[(&str, &str)],
        body: Option<(&str, &str)>,
    ) -> Answer {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(who) = who {
            req = match self.mode {
                Mode::Bearer => req.header(header::AUTHORIZATION, format!("Bearer {}", token(who))),
                Mode::Trusted => req.header(IDENTITY_HEADER, who),
            };
        }
        for (name, value) in fields {
            req = req.header(*name, *value);
        }
        let body = match body {
            Some((kind, text)) => {
                req = req.header(header::CONTENT_TYPE, kind);
                Body::from(text.to_string())
            }
            None => Body::empty(),
        };
        let router = crate::build_router(self.st.clone(), Vec::new());
        let resp = router.oneshot(req.body(body).expect("request")).await.expect("response");
        Answer { status: resp.status(), headers: resp.headers().clone() }
    }

    async fn put(&self, path: &str, kind: &str, text: &str) {
        let r = self.ask("PUT", &format!("/act/{path}"), Some("alice"), &[], Some((kind, text))).await;
        assert!(r.status.is_success(), "{:?} PUT {path}: {}", self.mode, r.status);
    }

    /// Asserts the status, the one `Cache-Control` line, and that `Vary` names each identity field once.
    #[track_caller]
    fn check(&self, label: &str, got: &Answer, status: StatusCode, cache: &str) {
        let label = format!("{:?} {label}", self.mode);
        assert_eq!(got.status, status, "{label}");
        let lines: Vec<_> = got.headers.get_all(header::CACHE_CONTROL).iter().map(|v| v.to_str().unwrap()).collect();
        assert_eq!(lines, [cache], "{label}");
        let vary: Vec<String> = got
            .headers
            .get_all(header::VARY)
            .iter()
            .flat_map(|v| v.to_str().unwrap().split(','))
            .map(|name| name.trim().to_ascii_lowercase())
            .collect();
        let identity: &[&str] = match self.mode {
            Mode::Bearer => &["authorization"],
            Mode::Trusted => &["authorization", IDENTITY_HEADER],
        };
        for name in identity {
            assert_eq!(vary.iter().filter(|v| v == name).count(), 1, "{label}: {vary:?}");
        }
    }
}

#[tokio::test]
async fn every_answer_of_an_object_read_says_who_may_keep_it() {
    for mode in [Mode::Bearer, Mode::Trusted] {
        let site = Site::new(mode);
        site.put("room/open", "application/json", r#"{"$policy":{"read":["public"]},"k":1}"#).await;
        site.put("room/mine", "application/json", r#"{"k":1}"#).await;
        for (who, other, cache) in [(Some("alice"), Some("bob"), "private, no-cache"), (None, None, "no-cache")] {
            let got = site.ask("GET", "/act/room/open", who, &[], None).await;
            site.check("200", &got, StatusCode::OK, cache);
            let tag = got.headers[header::ETAG].to_str().unwrap().to_string();
            let got = site.ask("HEAD", "/act/room/open", who, &[], None).await;
            site.check("HEAD", &got, StatusCode::OK, cache);
            let got = site.ask("GET", "/act/room/open", who, &[("if-none-match", &tag)], None).await;
            site.check("304", &got, StatusCode::NOT_MODIFIED, cache);
            let got = site.ask("GET", "/act/room/open", who, &[("if-match", "\"other\"")], None).await;
            site.check("412", &got, StatusCode::PRECONDITION_FAILED, cache);
            let absent = site.ask("GET", "/act/room/gone", other, &[], None).await;
            site.check("404 of no object", &absent, StatusCode::NOT_FOUND, cache);
            let hidden = site.ask("GET", "/act/room/mine", other, &[], None).await;
            site.check("404 of another's object", &hidden, StatusCode::NOT_FOUND, cache);
            assert_eq!(absent.headers, hidden.headers, "{mode:?}");
        }
    }
}

#[tokio::test]
async fn a_bearer_that_is_refused_gets_the_same_fields() {
    let site = Site::new(Mode::Bearer);
    let got = site.ask("GET", "/act/room/open", None, &[("authorization", "Bearer no")], None).await;
    site.check("401", &got, StatusCode::UNAUTHORIZED, "no-cache");
}

#[tokio::test]
async fn a_binary_value_and_a_facet_keep_their_own_cache_control() {
    for mode in [Mode::Bearer, Mode::Trusted] {
        let site = Site::new(mode);
        site.put("room/pic", "text/plain", "bytes").await;
        let own = "private, max-age=3600";
        let got = site.ask("GET", "/act/room/pic", Some("alice"), &[], None).await;
        site.check("binary 200", &got, StatusCode::OK, own);
        let tag = got.headers[header::ETAG].to_str().unwrap().to_string();
        let got = site.ask("GET", "/act/room/pic", Some("alice"), &[("if-none-match", &tag)], None).await;
        site.check("binary 304", &got, StatusCode::NOT_MODIFIED, own);
        let got = site.ask("GET", "/act/room/pic", Some("bob"), &[], None).await;
        site.check("binary 404", &got, StatusCode::NOT_FOUND, "private, no-cache");
        let got = site.ask("GET", "/act/room/pic", None, &[], None).await;
        site.check("binary 404, anonymous", &got, StatusCode::NOT_FOUND, "no-cache");
        let got = site.ask("GET", "/act/room/pic?meta=access", Some("alice"), &[], None).await;
        site.check("facet", &got, StatusCode::OK, "no-store");
    }
}
