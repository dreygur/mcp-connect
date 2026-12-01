//! HTML templates for OAuth authentication status pages.

pub fn success_page() -> &'static str {
    include_str!("templates/success.html")
}

/// Callback text comes from the URL, so anyone can put markup in it.
fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

pub fn error_page(error: &str, description: &str) -> String {
    include_str!("templates/error.html")
        .replace("{description}", &escape_html(description))
        .replace("{error}", &escape_html(error))
}
