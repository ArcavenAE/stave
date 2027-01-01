//! Coverage for how `stream_kind` walks a GraphQL connection.
//!
//! Two defects lived here, both invisible from a single-page response,
//! which is why every other test in this suite missed them:
//!
//!   * a zero-node page ended the read even when the connection said it
//!     had more, so a short read looked like a complete one; and
//!   * page size was derived from the remaining `--limit`, which is
//!     correct only when every fetched record is emitted. With a
//!     client-side predicate (`search`, `list --since`) the limit never
//!     advances on a non-match, so the page stayed pinned at `--limit`
//!     for the length of the whole connection.
//!
//! Both are properties of the SECOND page onward, so these tests all
//! serve a sequence.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::{Sandbox, connection_page, ids, request_variables, run, stderr_of, stdout_of};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

/// Serves a fixed list of response bodies in order, then repeats the
/// last one forever. Repeating rather than 404ing is deliberate: a test
/// for a non-terminating loop has to let the loop try to keep going.
struct Sequence {
    pages: Vec<Value>,
    served: Arc<AtomicUsize>,
}

impl Sequence {
    fn new(pages: Vec<Value>) -> Self {
        Self {
            pages,
            served: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl Respond for Sequence {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let n = self.served.fetch_add(1, Ordering::SeqCst);
        // A later request must ask for what follows the page before it.
        if let Some(previous) = n
            .checked_sub(1)
            .and_then(|i| self.pages.get(i).or(self.pages.last()))
        {
            if let Some(cursor) = offered_cursor(previous) {
                let sent: Value = serde_json::from_slice(&request.body).expect("json body");
                if sent["variables"]["after"] != cursor {
                    return ResponseTemplate::new(500).set_body_string("wrong after cursor");
                }
            }
        }
        let body = self
            .pages
            .get(n)
            .or_else(|| self.pages.last())
            .expect("Sequence needs at least one page");
        ResponseTemplate::new(200).set_body_json(body)
    }
}

/// The cursor a page says to continue from, if it has another page.
fn offered_cursor(page: &Value) -> Option<&str> {
    page["data"].as_object()?.values().find_map(|connection| {
        let info = &connection["pageInfo"];
        (info["hasNextPage"] == true).then(|| info["endCursor"].as_str())?
    })
}

async fn serve(server: &MockServer, pages: Vec<Value>) {
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(Sequence::new(pages))
        .mount(server)
        .await;
}

/// The `first` variable of every request the server received, in order.
async fn page_sizes(server: &MockServer) -> Vec<u64> {
    server
        .received_requests()
        .await
        .expect("wiremock records requests")
        .iter()
        .map(|r| {
            request_variables(&r.body)
                .get("first")
                .and_then(Value::as_u64)
                .expect("every list request carries `first`")
        })
        .collect()
}

fn issue(id: &str, ty: &str) -> Value {
    json!({"id": id, "type": ty, "severity": "HIGH"})
}

// ---------------------------------------------------------------------------
// Defect A: a zero-node page is not the end of the connection
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_empty_page_with_more_pages_is_followed_not_treated_as_the_end() {
    // The server has two records to give, with an empty page between
    // them. Before the fix this returned only the first, exit 0, with
    // nothing on stderr to say the read had been cut short.
    let server = MockServer::start().await;
    serve(
        &server,
        vec![
            connection_page("issuesV2", vec![issue("issue_01", "A")], Some("cursor_1")),
            connection_page("issuesV2", vec![], Some("cursor_2")),
            connection_page("issuesV2", vec![issue("issue_02", "B")], None),
        ],
    )
    .await;

    let sandbox = Sandbox::new();
    let out = run(sandbox
        .cmd()
        .args(["list", "issue", "--limit", "50"])
        .env("STAVE_ACCESS_TOKEN", "example-access-token")
        .env("STAVE_BASE_URL", format!("{}/graphql", server.uri())));
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert_eq!(ids(&stdout_of(&out)), ["issue_01", "issue_02"]);
}

#[tokio::test]
async fn following_an_empty_page_says_so_on_stderr() {
    // A silent short read is the part that hurt. Even now that the read
    // completes, the caller should be able to see that the connection
    // behaved oddly, and stdout stays the data contract.
    let server = MockServer::start().await;
    serve(
        &server,
        vec![
            connection_page("issuesV2", vec![], Some("cursor_1")),
            connection_page("issuesV2", vec![issue("issue_01", "A")], None),
        ],
    )
    .await;

    let sandbox = Sandbox::new();
    let out = run(sandbox
        .cmd()
        .args(["list", "issue", "--limit", "50"])
        .env("STAVE_ACCESS_TOKEN", "example-access-token")
        .env("STAVE_BASE_URL", format!("{}/graphql", server.uri())));
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert_eq!(ids(&stdout_of(&out)), ["issue_01"]);
    let err = stderr_of(&out);
    assert!(err.contains("empty page"), "{err}");
    assert!(
        err.contains("issuesV2"),
        "the warning names the field: {err}"
    );
}

#[tokio::test]
async fn a_cursor_that_does_not_advance_stops_the_read() {
    // This is the actual non-termination hazard the old code was
    // reaching for, and it has nothing to do with the page being empty.
    // The server hands back the same cursor forever; stave must stop,
    // and must say the read is incomplete rather than exiting quietly.
    let server = MockServer::start().await;
    serve(
        &server,
        vec![
            connection_page("issuesV2", vec![issue("issue_01", "A")], Some("stuck")),
            connection_page("issuesV2", vec![issue("issue_02", "B")], Some("stuck")),
        ],
    )
    .await;

    let sandbox = Sandbox::new();
    let out = run(sandbox
        .cmd()
        .args(["list", "issue", "--limit", "50"])
        .env("STAVE_ACCESS_TOKEN", "example-access-token")
        .env("STAVE_BASE_URL", format!("{}/graphql", server.uri())));
    assert_eq!(
        out.status.code(),
        Some(3),
        "a list stopped early is not a success: {}",
        stderr_of(&out)
    );
    assert_eq!(ids(&stdout_of(&out)), ["issue_01", "issue_02"]);
    let err = stderr_of(&out);
    assert!(err.contains("same cursor twice"), "{err}");
    assert!(err.contains("incomplete"), "{err}");
}

#[tokio::test]
async fn endless_empty_pages_with_fresh_cursors_are_bounded() {
    // Advancing cursors defeat the equality check, so the empty-page run
    // needs its own ceiling. Without it this pages against a live tenant
    // until someone notices.
    let server = MockServer::start().await;
    let mut pages = vec![connection_page(
        "issuesV2",
        vec![issue("issue_01", "A")],
        Some("cursor_0"),
    )];
    for i in 1..40 {
        pages.push(connection_page(
            "issuesV2",
            vec![],
            Some(&format!("cursor_{i}")),
        ));
    }
    serve(&server, pages).await;

    let sandbox = Sandbox::new();
    let out = run(sandbox
        .cmd()
        .args(["list", "issue", "--limit", "50"])
        .env("STAVE_ACCESS_TOKEN", "example-access-token")
        .env("STAVE_BASE_URL", format!("{}/graphql", server.uri())));
    assert_eq!(
        out.status.code(),
        Some(3),
        "a list stopped early is not a success: {}",
        stderr_of(&out)
    );
    assert_eq!(ids(&stdout_of(&out)), ["issue_01"]);
    assert!(
        stderr_of(&out).contains("consecutive empty pages"),
        "{}",
        stderr_of(&out)
    );
    // One page of data plus the bounded run of empty ones. The exact
    // ceiling is MAX_EMPTY_PAGES; the assertion is that a ceiling exists
    // and is nowhere near the 40 pages on offer.
    let requests = page_sizes(&server).await.len();
    assert!((2..=12).contains(&requests), "{requests} requests");
}

// ---------------------------------------------------------------------------
// Defect B: page size is a fetch concern, not an output concern
// ---------------------------------------------------------------------------

#[tokio::test]
async fn search_asks_for_whole_pages_regardless_of_limit() {
    // `--limit 5` describes the answer, not the request. `emitted` only
    // moves when the predicate matches, so deriving the page from it
    // pinned every request to 5 records for the length of a connection
    // that can hold twenty thousand.
    let server = MockServer::start().await;
    serve(
        &server,
        vec![
            connection_page(
                "issuesV2",
                vec![issue("issue_01", "CLOUD_CONFIGURATION")],
                Some("cursor_1"),
            ),
            connection_page(
                "issuesV2",
                vec![issue("issue_02", "TOXIC_COMBINATION")],
                None,
            ),
        ],
    )
    .await;

    let sandbox = Sandbox::new();
    let out = run(sandbox
        .cmd()
        .args(["search", "issue", "toxic", "--limit", "5"])
        .env("STAVE_ACCESS_TOKEN", "example-access-token")
        .env("STAVE_BASE_URL", format!("{}/graphql", server.uri())));
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert_eq!(ids(&stdout_of(&out)), ["issue_02"]);
    assert_eq!(
        page_sizes(&server).await,
        vec![500, 500],
        "a filtering read pages at MAX_PAGE_SIZE, not at --limit"
    );
}

#[tokio::test]
async fn list_since_asks_for_whole_pages_regardless_of_limit() {
    // `--since` is the same client-side predicate wearing a different
    // flag, and it had the same defect.
    let recent = chrono::Utc::now() - chrono::TimeDelta::hours(2);
    let ancient = chrono::Utc::now() - chrono::TimeDelta::days(400);

    let server = MockServer::start().await;
    serve(
        &server,
        vec![
            connection_page(
                "issuesV2",
                vec![json!({"id": "issue_old", "createdAt": ancient.to_rfc3339()})],
                Some("cursor_1"),
            ),
            connection_page(
                "issuesV2",
                vec![json!({"id": "issue_new", "createdAt": recent.to_rfc3339()})],
                None,
            ),
        ],
    )
    .await;

    let sandbox = Sandbox::new();
    let out = run(sandbox
        .cmd()
        .args(["list", "issue", "--since", "24h", "--limit", "3"])
        .env("STAVE_ACCESS_TOKEN", "example-access-token")
        .env("STAVE_BASE_URL", format!("{}/graphql", server.uri())));
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert_eq!(ids(&stdout_of(&out)), ["issue_new"]);
    assert_eq!(page_sizes(&server).await, vec![500, 500]);
}

#[tokio::test]
async fn an_unfiltered_list_still_asks_for_only_what_the_limit_needs() {
    // The other half of the contract. With no predicate, every fetched
    // record is emitted, so asking for more than the limit would pull
    // tenant data nobody requested. Fixing the filtered case must not
    // turn `--limit 3` into a 500-record read.
    let server = MockServer::start().await;
    serve(
        &server,
        vec![connection_page(
            "issuesV2",
            vec![issue("issue_01", "A"), issue("issue_02", "B")],
            Some("cursor_1"),
        )],
    )
    .await;

    let sandbox = Sandbox::new();
    let out = run(sandbox
        .cmd()
        .args(["list", "issue", "--limit", "3"])
        .env("STAVE_ACCESS_TOKEN", "example-access-token")
        .env("STAVE_BASE_URL", format!("{}/graphql", server.uri())));
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert_eq!(ids(&stdout_of(&out)), ["issue_01", "issue_02", "issue_01"]);
    assert_eq!(
        page_sizes(&server).await,
        vec![3, 1],
        "the second request asks only for the shortfall"
    );
}

// ---------------------------------------------------------------------------
// Defect C: a cut nested list is not a complete answer
// ---------------------------------------------------------------------------

/// A nested connection holding `received` of `total` items.
fn nested(received: usize, total: Option<usize>, more: bool) -> Value {
    let nodes: Vec<Value> = (0..received)
        .map(|i| json!({"id": format!("item_{i:03}")}))
        .collect();
    let mut connection = json!({
        "nodes": nodes,
        "pageInfo": {"hasNextPage": more, "endCursor": "inner_cursor"},
    });
    if let Some(total) = total {
        connection["totalCount"] = json!(total);
    }
    connection
}

fn framework(id: &str, controls: Value) -> Value {
    json!({
        "id": id,
        "name": id,
        "controls": controls,
        "cloudConfigurationRules": nested(2, Some(2), false),
    })
}

async fn list_frameworks(pages: Vec<Value>) -> std::process::Output {
    let server = MockServer::start().await;
    serve(&server, pages).await;
    let sandbox = Sandbox::new();
    run(sandbox
        .cmd()
        .args(["list", "security_framework", "--limit", "50"])
        .env("STAVE_ACCESS_TOKEN", "example-access-token")
        .env("STAVE_BASE_URL", format!("{}/graphql", server.uri())))
}

#[tokio::test]
async fn a_cut_nested_list_fails_and_counts_what_is_missing() {
    let out = list_frameworks(vec![connection_page(
        "securityFrameworks",
        vec![framework("framework_01", nested(100, Some(139), true))],
        None,
    )])
    .await;

    let err = stderr_of(&out);
    assert_eq!(
        out.status.code(),
        Some(3),
        "a cut nested list has its own exit status, not 0 and not a failed call's 1: {err}"
    );
    assert!(
        err.contains("framework_01") && err.contains("controls"),
        "stderr names the record and the list: {err}"
    );
    assert!(
        err.contains("39 missing"),
        "stderr counts what is missing: {err}"
    );
    assert!(
        !err.contains("cloudConfigurationRules"),
        "a whole list is not reported: {err}"
    );
    assert_eq!(ids(&stdout_of(&out)), ["framework_01"]);
}

#[tokio::test]
async fn every_cut_record_is_named_and_the_walk_still_finishes() {
    let out = list_frameworks(vec![
        connection_page(
            "securityFrameworks",
            vec![framework("framework_01", nested(100, Some(101), true))],
            Some("cursor_1"),
        ),
        connection_page(
            "securityFrameworks",
            vec![framework("framework_02", nested(100, Some(150), true))],
            None,
        ),
    ])
    .await;

    let err = stderr_of(&out);
    assert_eq!(
        out.status.code(),
        Some(3),
        "a cut nested list exits 3: {err}"
    );
    assert!(
        err.contains("framework_01") && err.contains("1 missing"),
        "{err}"
    );
    assert!(
        err.contains("framework_02") && err.contains("50 missing"),
        "{err}"
    );
    assert_eq!(ids(&stdout_of(&out)), ["framework_01", "framework_02"]);
}

#[tokio::test]
async fn a_cut_nested_list_with_no_total_still_fails() {
    let out = list_frameworks(vec![connection_page(
        "securityFrameworks",
        vec![framework("framework_01", nested(100, None, true))],
        None,
    )])
    .await;

    let err = stderr_of(&out);
    assert_eq!(
        out.status.code(),
        Some(3),
        "a cut nested list exits 3: {err}"
    );
    assert!(err.contains("missing count unknown"), "{err}");
}

#[tokio::test]
async fn whole_nested_lists_still_exit_zero() {
    let out = list_frameworks(vec![connection_page(
        "securityFrameworks",
        vec![framework("framework_01", nested(100, Some(100), false))],
        None,
    )])
    .await;

    let err = stderr_of(&out);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(!err.contains("is cut"), "{err}");
}

/// `list` over one framework whose `controls` field is `controls`.
async fn list_one(controls: Value) -> std::process::Output {
    list_frameworks(vec![connection_page(
        "securityFrameworks",
        vec![framework("framework_01", controls)],
        None,
    )])
    .await
}

fn hundred_of(total: Option<usize>, page_info: Option<Value>) -> Value {
    let mut connection = nested(100, total, false);
    match page_info {
        Some(page_info) => connection["pageInfo"] = page_info,
        None => {
            connection.as_object_mut().unwrap().remove("pageInfo");
        }
    }
    connection
}

#[tokio::test]
async fn a_total_above_what_was_received_is_a_cut_list() {
    for page_info in [
        Some(json!({"hasNextPage": false})),
        Some(json!({"hasNextPage": null})),
        Some(Value::Null),
        None,
    ] {
        let out = list_one(hundred_of(Some(139), page_info.clone())).await;
        let err = stderr_of(&out);
        assert_eq!(out.status.code(), Some(3), "{page_info:?}: {err}");
        assert!(err.contains("39 missing"), "{page_info:?}: {err}");
    }
}

#[tokio::test]
async fn missing_or_malformed_page_data_says_the_list_may_be_cut() {
    for page_info in [
        Some(json!({})),
        Some(json!({"hasNextPage": "yes"})),
        Some(Value::Null),
        None,
    ] {
        let out = list_one(hundred_of(None, page_info.clone())).await;
        let err = stderr_of(&out);
        assert_eq!(out.status.code(), Some(3), "{page_info:?}: {err}");
        assert!(err.contains("controls may be cut"), "{page_info:?}: {err}");
        assert_eq!(ids(&stdout_of(&out)), ["framework_01"]);
    }
}

#[tokio::test]
async fn null_or_absent_nodes_with_more_pages_count_as_none_received() {
    let page_info = json!({"hasNextPage": true, "endCursor": "inner_cursor"});
    for controls in [
        json!({"totalCount": 139, "nodes": null, "pageInfo": page_info}),
        json!({"totalCount": 139, "pageInfo": page_info}),
    ] {
        let out = list_one(controls.clone()).await;
        let err = stderr_of(&out);
        assert_eq!(out.status.code(), Some(3), "{controls}: {err}");
        assert!(err.contains("0 received, 139 missing"), "{controls}: {err}");
    }
}

#[tokio::test]
async fn an_ordinary_object_with_a_nodes_key_is_not_a_list() {
    let out = list_one(json!({"nodes": 3, "name": "cluster"})).await;

    let err = stderr_of(&out);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(!err.contains("cut"), "{err}");
}

#[tokio::test]
async fn a_whole_list_with_no_total_still_exits_zero() {
    let out = list_one(nested(100, None, false)).await;

    let err = stderr_of(&out);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(!err.contains("cut"), "{err}");
}

#[tokio::test]
async fn no_nodes_and_no_total_says_the_list_may_be_cut() {
    let page_info = json!({"hasNextPage": false});
    for controls in [
        json!({"nodes": null, "pageInfo": page_info}),
        json!({"pageInfo": page_info}),
    ] {
        let out = list_one(controls.clone()).await;
        let err = stderr_of(&out);
        assert_eq!(out.status.code(), Some(3), "{controls}: {err}");
        assert!(err.contains("controls may be cut"), "{controls}: {err}");
    }
}

#[tokio::test]
async fn an_empty_array_or_a_zero_total_is_a_whole_list() {
    let page_info = json!({"hasNextPage": false});
    for controls in [
        json!({"nodes": [], "pageInfo": page_info}),
        json!({"totalCount": 0, "nodes": null, "pageInfo": page_info}),
        json!({"totalCount": 0, "pageInfo": page_info}),
    ] {
        let out = list_one(controls.clone()).await;
        let err = stderr_of(&out);
        assert_eq!(out.status.code(), Some(0), "{controls}: {err}");
        assert!(!err.contains("cut"), "{controls}: {err}");
    }
}

/// `controls` is reported whole: exit 0 and nothing said.
async fn assert_whole(controls: Value) {
    let out = list_one(controls.clone()).await;
    let err = stderr_of(&out);
    assert_eq!(out.status.code(), Some(0), "{controls}: {err}");
    assert!(!err.contains("cut"), "{controls}: {err}");
}

#[tokio::test]
async fn a_total_equal_to_what_arrived_is_whole_without_page_info() {
    let mut one = nested(1, Some(1), false);
    one.as_object_mut().unwrap().remove("pageInfo");
    assert_whole(one).await;
}

#[tokio::test]
async fn a_total_equal_to_what_arrived_is_whole_with_bad_page_data() {
    for page_info in [json!({}), json!({"hasNextPage": "yes"}), Value::Null] {
        assert_whole(hundred_of(Some(100), Some(page_info))).await;
    }
}

#[tokio::test]
async fn null_nodes_with_a_zero_total_and_no_page_info_is_whole() {
    assert_whole(json!({"totalCount": 0, "nodes": null})).await;
}

#[tokio::test]
async fn more_pages_is_cut_even_when_the_total_equals_what_arrived() {
    let out = list_one(nested(100, Some(100), true)).await;

    let err = stderr_of(&out);
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert!(err.contains("controls is cut"), "{err}");
}

// ---------------------------------------------------------------------------
// An outer list that stops before its end is a partial answer: exit 3
// ---------------------------------------------------------------------------

/// Runs `stave <args>` against a server that serves `pages` in order.
async fn stave_against(pages: Vec<Value>, args: &[&str]) -> std::process::Output {
    let server = MockServer::start().await;
    serve(&server, pages).await;
    let sandbox = Sandbox::new();
    run(sandbox
        .cmd()
        .args(args)
        .env("STAVE_ACCESS_TOKEN", "example-access-token")
        .env("STAVE_BASE_URL", format!("{}/graphql", server.uri())))
}

fn issue_page(id: &str, cursor: Option<&str>) -> Value {
    connection_page("issuesV2", vec![issue(id, "A")], cursor)
}

#[tokio::test]
async fn a_repeated_cursor_on_a_later_page_fails_after_writing_what_was_read() {
    let out = stave_against(
        vec![
            issue_page("issue_01", Some("c1")),
            issue_page("issue_02", Some("c2")),
            issue_page("issue_03", Some("c3")),
            issue_page("issue_04", Some("c3")),
        ],
        &["list", "issue", "--limit", "50"],
    )
    .await;

    let err = stderr_of(&out);
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert_eq!(
        ids(&stdout_of(&out)),
        ["issue_01", "issue_02", "issue_03", "issue_04"]
    );
    assert!(err.contains("same cursor twice"), "{err}");
    assert!(err.contains("stopped before its end"), "{err}");
}

#[tokio::test]
async fn a_search_stopped_early_fails() {
    let out = stave_against(
        vec![
            issue_page("issue_01", Some("stuck")),
            issue_page("issue_02", Some("stuck")),
        ],
        &["search", "issue", "no-such-text", "--limit", "50"],
    )
    .await;

    let err = stderr_of(&out);
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert!(err.contains("stopped before its end"), "{err}");
}

#[tokio::test]
async fn a_stopped_list_with_a_cut_nested_list_names_both_reasons() {
    let page = |id: &str| {
        connection_page(
            "securityFrameworks",
            vec![framework(id, nested(100, Some(139), true))],
            Some("stuck"),
        )
    };
    let out = stave_against(
        vec![page("framework_01"), page("framework_02")],
        &["list", "security_framework", "--limit", "50"],
    )
    .await;

    let err = stderr_of(&out);
    assert_eq!(out.status.code(), Some(3), "{err}");
    let last = err.trim_end().lines().last().unwrap_or("");
    assert!(last.contains("stopped before its end"), "{err}");
    assert!(last.contains("2 nested list(s)"), "{err}");
}

#[tokio::test]
async fn a_complete_walk_still_exits_zero() {
    let out = stave_against(
        vec![
            issue_page("issue_01", Some("c1")),
            issue_page("issue_02", None),
        ],
        &["list", "issue", "--limit", "50"],
    )
    .await;

    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(ids(&stdout_of(&out)), ["issue_01", "issue_02"]);
}

#[tokio::test]
async fn an_empty_result_still_exits_zero() {
    let out = stave_against(
        vec![connection_page("issuesV2", vec![], None)],
        &["list", "issue", "--limit", "50"],
    )
    .await;

    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
}

#[tokio::test]
async fn the_callers_limit_is_not_an_early_stop() {
    let out = stave_against(
        vec![
            issue_page("issue_01", Some("c1")),
            issue_page("issue_02", None),
        ],
        &["list", "issue", "--limit", "1"],
    )
    .await;

    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(ids(&stdout_of(&out)), ["issue_01"]);
}

#[tokio::test]
async fn the_callers_limit_reached_as_a_cursor_repeats_still_exits_zero() {
    let out = stave_against(
        vec![
            issue_page("issue_01", Some("stuck")),
            issue_page("issue_02", Some("stuck")),
        ],
        &["list", "issue", "--limit", "2"],
    )
    .await;

    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(ids(&stdout_of(&out)), ["issue_01", "issue_02"]);
}

// ---------------------------------------------------------------------------
// Silent ends: the response does not show that the list is finished
// ---------------------------------------------------------------------------

/// A response whose `issuesV2` field is exactly `connection`.
fn raw_page(connection: Value) -> Value {
    json!({"data": {"issuesV2": connection}})
}

fn one_issue(page_info: Value) -> Value {
    raw_page(json!({"nodes": [issue("issue_01", "A")], "pageInfo": page_info}))
}

async fn list_issues(pages: Vec<Value>, limit: &str) -> std::process::Output {
    stave_against(pages, &["list", "issue", "--limit", limit]).await
}

fn assert_stopped(out: &std::process::Output, why: &str, case: &Value) {
    let err = stderr_of(out);
    assert_eq!(out.status.code(), Some(3), "{case}: {err}");
    assert!(err.contains(why), "{case}: {err}");
    assert!(err.contains("stopped before its end"), "{case}: {err}");
}

#[tokio::test]
async fn more_pages_with_no_usable_cursor_fails() {
    for page_info in [
        json!({"hasNextPage": true}),
        json!({"hasNextPage": true, "endCursor": null}),
        json!({"hasNextPage": true, "endCursor": 7}),
        json!({"hasNextPage": true, "endCursor": ""}),
    ] {
        // A clean last page follows, so following a bad cursor would
        // look like success.
        let out = list_issues(
            vec![one_issue(page_info.clone()), issue_page("issue_02", None)],
            "50",
        )
        .await;

        assert_stopped(&out, "no cursor", &page_info);
        assert_eq!(ids(&stdout_of(&out)), ["issue_01"], "{page_info}");
    }
}

#[tokio::test]
async fn missing_or_malformed_page_data_on_the_list_fails() {
    for connection in [
        json!({"nodes": [issue("issue_01", "A")]}),
        json!({"nodes": [issue("issue_01", "A")], "pageInfo": null}),
        json!({"nodes": [issue("issue_01", "A")], "pageInfo": {"endCursor": "c1"}}),
        json!({"nodes": [issue("issue_01", "A")], "pageInfo": {"hasNextPage": "false"}}),
        json!({"nodes": []}),
    ] {
        let out = list_issues(vec![raw_page(connection.clone())], "50").await;

        assert_stopped(&out, "whether there is another page", &connection);
    }
}

#[tokio::test]
async fn a_response_with_no_list_of_records_fails() {
    let done = json!({"hasNextPage": false, "endCursor": null});
    for body in [
        json!({"data": {}}),
        json!({"data": null}),
        json!({}),
        raw_page(Value::Null),
        raw_page(json!({"pageInfo": done})),
        raw_page(json!({"nodes": null, "pageInfo": done})),
        raw_page(json!({"nodes": {}, "pageInfo": done})),
    ] {
        let out = list_issues(vec![body.clone()], "50").await;

        assert_stopped(&out, "no list of records", &body);
    }
}

#[tokio::test]
async fn graphql_errors_stay_an_operation_failure() {
    let out = list_issues(
        vec![json!({"data": {"issuesV2": null}, "errors": [{"message": "denied"}]})],
        "50",
    )
    .await;

    assert_eq!(out.status.code(), Some(1), "{}", stderr_of(&out));
}

#[tokio::test]
async fn a_last_page_with_a_null_cursor_exits_zero() {
    let done = json!({"hasNextPage": false, "endCursor": null});
    for connection in [
        json!({"nodes": [issue("issue_01", "A")], "pageInfo": done}),
        json!({"nodes": [], "pageInfo": done}),
    ] {
        let out = list_issues(vec![raw_page(connection.clone())], "50").await;

        assert_eq!(
            out.status.code(),
            Some(0),
            "{connection}: {}",
            stderr_of(&out)
        );
    }
}

#[tokio::test]
async fn the_callers_limit_reached_on_a_faulty_page_exits_zero() {
    // A page with no list of records cannot reach a limit, so the cursor
    // and page data faults are the ones to pin.
    for page_info in [
        json!({"hasNextPage": true}),
        json!({"hasNextPage": true, "endCursor": ""}),
        json!({}),
        Value::Null,
    ] {
        let out = list_issues(vec![one_issue(page_info.clone())], "1").await;

        assert_eq!(
            out.status.code(),
            Some(0),
            "{page_info}: {}",
            stderr_of(&out)
        );
        assert_eq!(ids(&stdout_of(&out)), ["issue_01"], "{page_info}");
    }
}

fn control(id: &str) -> Value {
    json!({"id": id, "name": format!("control {id}")})
}

/// `stave list` with `args` against a mock that serves `pages`.
async fn list_with(server: &MockServer, args: &[&str], pages: Vec<Value>) -> std::process::Output {
    serve(server, pages).await;
    let sandbox = Sandbox::new();
    run(sandbox
        .cmd()
        .arg("list")
        .args(args)
        .env("STAVE_ACCESS_TOKEN", "example-access-token")
        .env("STAVE_BASE_URL", format!("{}/graphql", server.uri())))
}

async fn variables_sent(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .expect("requests are recorded")
        .iter()
        .map(|request| {
            let body: Value = serde_json::from_slice(&request.body).expect("json body");
            body["variables"].clone()
        })
        .collect()
}

#[tokio::test]
async fn a_frameworks_controls_are_listed_through_every_page() {
    let server = MockServer::start().await;
    let out = list_with(
        &server,
        &["control", "--framework", "framework_01", "--limit", "10"],
        vec![
            connection_page("controls", vec![control("control_01")], Some("cursor_1")),
            connection_page("controls", vec![control("control_02")], None),
        ],
    )
    .await;

    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(ids(&stdout_of(&out)), ["control_01", "control_02"]);
    let sent = variables_sent(&server).await;
    assert_eq!(sent.len(), 2);
    for variables in sent {
        assert_eq!(
            variables["filterBy"],
            json!({"securityFramework": ["framework_01"]}),
            "every page carries the filter"
        );
    }
}

#[tokio::test]
async fn a_control_list_without_a_framework_sends_no_filter() {
    let server = MockServer::start().await;
    let out = list_with(
        &server,
        &["control"],
        vec![connection_page(
            "controls",
            vec![control("control_01")],
            None,
        )],
    )
    .await;

    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    let sent = variables_sent(&server).await;
    assert!(sent[0].get("filterBy").is_none(), "{}", sent[0]);
}

#[tokio::test]
async fn a_framework_on_another_kind_is_refused_before_any_request() {
    let server = MockServer::start().await;
    let out = list_with(
        &server,
        &["issue", "--framework", "framework_01"],
        vec![connection_page("issuesV2", vec![], None)],
    )
    .await;

    let err = stderr_of(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("--framework applies to `list control`"),
        "stderr says where the option applies: {err}"
    );
    assert!(variables_sent(&server).await.is_empty());
}

#[tokio::test]
async fn a_cut_controls_list_names_the_command_that_lists_them_all() {
    let out = list_frameworks(vec![connection_page(
        "securityFrameworks",
        vec![framework("framework_01", nested(100, Some(139), true))],
        None,
    )])
    .await;

    let err = stderr_of(&out);
    assert!(
        err.contains("stave list control --framework framework_01 --limit 139"),
        "{err}"
    );
}

const NO_CONTROL_MATCHED: &str = "no control matched this framework id";

#[tokio::test]
async fn an_empty_framework_answer_is_not_left_to_read_as_no_controls() {
    let server = MockServer::start().await;
    let out = list_with(
        &server,
        &["control", "--framework", "framework_01"],
        vec![connection_page("controls", vec![], None)],
    )
    .await;

    let err = stderr_of(&out);
    assert_eq!(
        out.status.code(),
        Some(0),
        "an empty framework can be true: {err}"
    );
    assert_eq!(err.matches(NO_CONTROL_MATCHED).count(), 1, "{err}");
    assert!(err.contains("not confirmed"), "{err}");
}

#[tokio::test]
async fn the_empty_answer_note_needs_the_option_and_an_empty_answer() {
    for (args, records) in [
        (vec!["control"], vec![]),
        (
            vec!["control", "--framework", "framework_01"],
            vec![control("control_01")],
        ),
    ] {
        let server = MockServer::start().await;
        let out = list_with(
            &server,
            &args,
            vec![connection_page("controls", records, None)],
        )
        .await;
        let err = stderr_of(&out);
        assert!(!err.contains(NO_CONTROL_MATCHED), "{args:?}: {err}");
    }
}

#[tokio::test]
async fn no_command_is_offered_for_an_id_that_would_not_work_as_an_argument() {
    for id in ["", "-framework", "--help"] {
        let out = list_frameworks(vec![connection_page(
            "securityFrameworks",
            vec![framework(id, nested(100, Some(139), true))],
            None,
        )])
        .await;

        let err = stderr_of(&out);
        assert!(err.contains("39 missing"), "still reported cut: {err}");
        assert!(!err.contains("--framework"), "{id:?}: {err}");
    }
}

#[test]
fn help_says_what_an_empty_framework_answer_can_mean() {
    let out = run(Sandbox::new().cmd().args(["list", "--help"]));
    let help = stdout_of(&out)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(help.contains("not confirmed"), "{help}");
}

async fn controls_note(controls: Value) -> String {
    let out = list_frameworks(vec![connection_page(
        "securityFrameworks",
        vec![framework("framework_01", controls)],
        None,
    )])
    .await;
    stderr_of(&out)
}

#[tokio::test]
async fn no_command_is_offered_without_a_total_above_what_arrived() {
    for controls in [
        nested(100, None, true),
        nested(100, Some(100), true),
        nested(100, Some(90), true),
    ] {
        let err = controls_note(controls).await;
        assert!(err.contains("controls is cut"), "still reported cut: {err}");
        assert!(!err.contains("--framework"), "{err}");
    }
}

#[tokio::test]
async fn the_offered_command_says_what_it_cannot_promise() {
    let err = controls_note(nested(100, Some(139), true)).await;
    for said in ["not confirmed", "--profile", "--api-url"] {
        assert!(err.contains(said), "{said}: {err}");
    }
}

#[tokio::test]
async fn an_empty_framework_id_is_refused_before_any_request() {
    for id in ["", "  "] {
        let server = MockServer::start().await;
        let out = list_with(
            &server,
            &["control", "--framework", id],
            vec![connection_page("controls", vec![], None)],
        )
        .await;

        let err = stderr_of(&out);
        assert_eq!(out.status.code(), Some(1), "{id:?}: {err}");
        assert!(err.contains("--framework needs an id"), "{id:?}: {err}");
        assert!(variables_sent(&server).await.is_empty(), "{id:?}");
    }
}
