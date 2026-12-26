//! The embedded single-page UI and the security headers on every response.
//!
//! The UI is plain HTML, CSS, JavaScript ES modules and fonts compiled into
//! the binary with `include_bytes!`; there is no build step and no external
//! resource. The Content-Security-Policy allows scripts, styles and
//! connections from the studio's own origin only: no inline script, no
//! `eval`, no framing.

use axum::extract::Request;
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

pub const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
img-src 'self' data:; connect-src 'self'; font-src 'self'; manifest-src 'self'; \
base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

const CSS: &str = "text/css; charset=utf-8";
const JS: &str = "text/javascript; charset=utf-8";
const SVG: &str = "image/svg+xml";
const TEXT: &str = "text/plain; charset=utf-8";
const TTF: &str = "font/ttf";

/// (published path, content type, contents)
pub type Asset = (&'static str, &'static str, &'static [u8]);

/// A file of `ui/`, published under `/assets/` with the same path.
macro_rules! asset {
    ($path:literal, $type:expr) => {
        (
            concat!("/assets/", $path),
            $type,
            include_bytes!(concat!("../ui/", $path)),
        )
    };
}

/// Every file of `ui/` except `index.html`.
pub const ASSETS: &[Asset] = &[
    asset!("css/base.css", CSS),
    asset!("css/components.css", CSS),
    asset!("css/dashboard.css", CSS),
    asset!("css/dialogs.css", CSS),
    asset!("css/explain.css", CSS),
    asset!("css/explorer.css", CSS),
    asset!("css/panels.css", CSS),
    asset!("css/query.css", CSS),
    asset!("css/results.css", CSS),
    asset!("css/shell.css", CSS),
    asset!("favicon.svg", SVG),
    asset!("fonts/Roboto-Regular.ttf", TTF),
    asset!("fonts/SourceCodePro-Regular.ttf", TTF),
    asset!("fonts/LICENSE-APACHE-2.0.txt", TEXT),
    asset!("fonts/LICENSE-OFL-1.1.txt", TEXT),
    asset!("fonts/README.txt", TEXT),
    asset!("js/api.js", JS),
    asset!("js/charts.js", JS),
    asset!("js/connections.js", JS),
    asset!("js/dashboard.js", JS),
    asset!("js/dom.js", JS),
    asset!("js/editor.js", JS),
    asset!("js/export.js", JS),
    asset!("js/icons.js", JS),
    asset!("js/json.js", JS),
    asset!("js/main.js", JS),
    asset!("js/preferences.js", JS),
    asset!("js/query.js", JS),
    asset!("js/querylog.js", JS),
    asset!("js/schema.js", JS),
    asset!("js/sql.js", JS),
    asset!("js/tree.js", JS),
    asset!("js/util.js", JS),
    asset!("js/dashboard/activity.js", JS),
    asset!("js/dashboard/cards.js", JS),
    asset!("js/dashboard/configuration.js", JS),
    asset!("js/dashboard/index.js", JS),
    asset!("js/dashboard/logs.js", JS),
    asset!("js/dashboard/page.js", JS),
    asset!("js/dashboard/state.js", JS),
    asset!("js/dashboard/system.js", JS),
    asset!("js/dashboard/welcome.js", JS),
    asset!("js/dialogs/about.js", JS),
    asset!("js/dialogs/export.js", JS),
    asset!("js/dialogs/help.js", JS),
    asset!("js/dialogs/index.js", JS),
    asset!("js/dialogs/quicksearch.js", JS),
    asset!("js/dialogs/servers.js", JS),
    asset!("js/dialogs/shortcut-editor.js", JS),
    asset!("js/dialogs/shortcuts.js", JS),
    asset!("js/explain/analysis.js", JS),
    asset!("js/explain/diagram.js", JS),
    asset!("js/explain/index.js", JS),
    asset!("js/explain/plan.js", JS),
    asset!("js/explorer/actions.js", JS),
    asset!("js/explorer/filter.js", JS),
    asset!("js/explorer/index.js", JS),
    asset!("js/explorer/model.js", JS),
    asset!("js/explorer/search.js", JS),
    asset!("js/panels/dependencies.js", JS),
    asset!("js/panels/filters.js", JS),
    asset!("js/panels/form.js", JS),
    asset!("js/panels/index.js", JS),
    asset!("js/panels/processes.js", JS),
    asset!("js/panels/properties.js", JS),
    asset!("js/panels/sql.js", JS),
    asset!("js/panels/statistics.js", JS),
    asset!("js/query/complete.js", JS),
    asset!("js/query/connection.js", JS),
    asset!("js/query/files.js", JS),
    asset!("js/query/find.js", JS),
    asset!("js/query/history.js", JS),
    asset!("js/query/index.js", JS),
    asset!("js/query/macros.js", JS),
    asset!("js/query/runner.js", JS),
    asset!("js/query/scratch.js", JS),
    asset!("js/query/statusbar.js", JS),
    asset!("js/query/toolbar.js", JS),
    asset!("js/query/welcome.js", JS),
    asset!("js/results/cells.js", JS),
    asset!("js/results/copy.js", JS),
    asset!("js/results/graph.js", JS),
    asset!("js/results/grid.js", JS),
    asset!("js/results/index.js", JS),
    asset!("js/results/messages.js", JS),
    asset!("js/results/output.js", JS),
    asset!("js/results/viewer.js", JS),
    asset!("js/shell/actions.js", JS),
    asset!("js/shell/appbar.js", JS),
    asset!("js/shell/breadcrumbs.js", JS),
    asset!("js/shell/commands.js", JS),
    asset!("js/shell/context.js", JS),
    asset!("js/shell/dock-model.js", JS),
    asset!("js/shell/dock.js", JS),
    asset!("js/shell/events.js", JS),
    asset!("js/shell/login.js", JS),
    asset!("js/shell/prefs.js", JS),
    asset!("js/shell/selection.js", JS),
    asset!("js/shell/servers.js", JS),
    asset!("js/shell/shortcuts.js", JS),
    asset!("js/shell/theme.js", JS),
    asset!("js/shell/workspace.js", JS),
    asset!("js/ui/button.js", JS),
    asset!("js/ui/dialog.js", JS),
    asset!("js/ui/field.js", JS),
    asset!("js/ui/keys.js", JS),
    asset!("js/ui/layers.js", JS),
    asset!("js/ui/menu.js", JS),
    asset!("js/ui/object-dialog.js", JS),
    asset!("js/ui/properties.js", JS),
    asset!("js/ui/select.js", JS),
    asset!("js/ui/split.js", JS),
    asset!("js/ui/state.js", JS),
    asset!("js/ui/table.js", JS),
    asset!("js/ui/tabs.js", JS),
    asset!("js/ui/toast.js", JS),
    asset!("js/ui/toggles.js", JS),
    asset!("js/ui/toolbar.js", JS),
    asset!("js/ui/tooltip.js", JS),
];

pub const INDEX_HTML: &str = include_str!("../ui/index.html");

/// `GET /` and `GET /index.html`.
pub async fn index() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        INDEX_HTML,
    )
        .into_response()
}

/// `GET /assets/...`.
pub async fn asset(uri: axum::http::Uri) -> Response {
    match ASSETS.iter().find(|(p, _, _)| *p == uri.path()) {
        Some((_, ct, body)) => (
            [
                (header::CONTENT_TYPE, *ct),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            *body,
        )
            .into_response(),
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

/// Adds the security headers to every response. `hsts`: the studio serves TLS.
pub async fn security_headers(hsts: bool, req: Request, next: Next) -> Response {
    let api = req.uri().path().starts_with("/api/");
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    let set = |h: &mut axum::http::HeaderMap, k: &'static str, v: &'static str| {
        h.insert(k, HeaderValue::from_static(v));
    };
    set(h, "content-security-policy", CSP);
    set(h, "x-content-type-options", "nosniff");
    set(h, "x-frame-options", "DENY");
    set(h, "referrer-policy", "no-referrer");
    set(h, "cross-origin-opener-policy", "same-origin");
    set(h, "cross-origin-resource-policy", "same-origin");
    set(
        h,
        "permissions-policy",
        "camera=(), microphone=(), geolocation=(), payment=(), usb=()",
    );
    if hsts {
        set(h, "strict-transport-security", "max-age=31536000");
    }
    if api {
        set(h, "cache-control", "no-store");
    }
    resp
}
