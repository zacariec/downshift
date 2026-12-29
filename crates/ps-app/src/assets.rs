const INDEX_HTML: &str = include_str!("../../../ui/index.html");
const TOKENS_CSS: &str = include_str!("../../../ui/tokens.css");
const FLUENT_CSS: &str = include_str!("../../../ui/fluent.css");
const APP_JS: &str = include_str!("../../../ui/app.js");

pub fn build_surface_html(surface: &str) -> String {
    INDEX_HTML
        .replace("/*__TOKENS_CSS__*/", TOKENS_CSS)
        .replace("/*__FLUENT_CSS__*/", FLUENT_CSS)
        .replace("/*__SURFACE__*/", surface)
        .replace("/*__APP_JS__*/", APP_JS)
}
