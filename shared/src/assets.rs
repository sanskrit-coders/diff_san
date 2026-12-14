//! Shared CSS/JS asset embedding and template injection for diff_san frontends.
//! Mirrors `pull_requests_san/assets/__init__.py` placeholder replacement.

pub fn shared_diff_css() -> &'static str {
    include_str!("../../assets/diff_viewer.css")
}

pub fn shared_diff_js() -> &'static str {
    include_str!("../../assets/diff_viewer.js")
}

pub fn shared_diff_engine_js() -> &'static str {
    include_str!("../../assets/diff_engine.js")
}

pub fn pr_static_adapter_js() -> &'static str {
    include_str!("../../assets/pr_static_adapter.js")
}

pub fn render_html_with_shared_assets(template_html: &str) -> String {
    template_html
        .replace("/* {{SHARED_DIFF_CSS}} */", shared_diff_css())
        .replace("// {{SHARED_DIFF_ENGINE_JS}}", shared_diff_engine_js())
        .replace("// {{SHARED_DIFF_JS}}", shared_diff_js())
        .replace("// {{PR_STATIC_ADAPTER_JS}}", pr_static_adapter_js())
}
