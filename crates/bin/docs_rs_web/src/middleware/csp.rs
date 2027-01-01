use crate::{
    config::{ApexUrl, Config},
    extractors::RequestedHost,
};
use axum::{
    extract::{Request as AxumHttpRequest, State},
    middleware::Next,
    response::Response as AxumResponse,
};
use base64::{Engine, engine::general_purpose::STANDARD as b64};
use std::{
    collections::BTreeSet,
    fmt::Write,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use url::Url;

pub(crate) struct Csp {
    nonce: String,
    suppress: AtomicBool,
    frame_origins: Mutex<BTreeSet<String>>,
    /// Set on crate subdomains: our own pages there load styles,
    /// fonts & partials from the apex.
    apex_origin: Option<ApexUrl>,
    /// The configured head scripts may start workers from `blob:` URLs.
    allow_blob_workers: bool,
}

impl Csp {
    fn new() -> Self {
        // Nonces need to be different for each single request in order to maintain security, so we
        // generate a new one with a cryptographically-secure generator for each request.
        let mut random = [0u8; 36];
        getrandom::fill(&mut random).expect("failed to generate a nonce");

        Self {
            nonce: b64.encode(random),
            suppress: AtomicBool::new(false),
            frame_origins: Mutex::new(BTreeSet::new()),
            apex_origin: None,
            allow_blob_workers: false,
        }
    }

    pub(crate) fn suppress(&self, suppress: bool) {
        self.suppress.store(suppress, Ordering::Relaxed);
    }

    pub(crate) fn nonce(&self) -> &str {
        &self.nonce
    }

    pub(crate) fn allow_frame(&self, url: &Url) {
        if matches!(url.scheme(), "http" | "https") {
            self.frame_origins
                .lock()
                .unwrap()
                .insert(url.origin().ascii_serialization());
        }
    }

    fn render(&self, content_type: ContentType) -> Option<String> {
        if self.suppress.load(Ordering::Relaxed) {
            return None;
        }
        let mut result = String::new();

        // Disable everything by default
        result.push_str("default-src 'none'");

        // Disable the <base> HTML tag to prevent injected HTML content from changing the base URL
        // of all relative links included in the website.
        result.push_str("; base-uri 'none'");

        // Allow loading images from the same origin. This is added to every response regardless of
        // the MIME type to allow loading favicons.
        //
        // Images from other HTTPS origins are also temporary allowed until issue #66 is fixed.
        result.push_str("; img-src 'self' https:");

        let apex_origin = self
            .apex_origin
            .as_deref()
            .map(|url| format!(" {}", url.origin().ascii_serialization()))
            .unwrap_or_default();

        // only needed for a local `http://` apex, `https:` is already allowed above.
        result.push_str(&apex_origin);

        match content_type {
            ContentType::Html => self.render_html(&mut result, &apex_origin),
            ContentType::Svg => self.render_svg(&mut result),
            ContentType::Other => {}
        }

        Some(result)
    }

    fn render_html(&self, result: &mut String, apex_origin: &str) {
        {
            let origins = self.frame_origins.lock().unwrap();
            if !origins.is_empty() {
                result.push_str("; frame-src");
                for origin in origins.iter() {
                    write!(result, " {origin}").unwrap();
                }
            }
        };

        // Allow loading any CSS file from the current origin.
        write!(result, "; style-src 'self'{apex_origin}").unwrap();

        // Allow loading any font from the current origin.
        write!(result, "; font-src 'self'{apex_origin}").unwrap();

        // Allow XHR.
        write!(result, "; connect-src 'self'{apex_origin}").unwrap();

        // Only allow scripts with the random nonce attached to them.
        //
        // We can't just allow 'self' here, as users can upload arbitrary .js files as part of
        // their documentation and 'self' would allow their execution. Instead, every allowed
        // script must include the random nonce in it, which an attacker is not able to guess.
        //
        // This `.unwrap` is safe since the `Write` impl on str can never fail.
        write!(result, "; script-src 'nonce-{}'", self.nonce).unwrap();

        // Only scripts that are already running can create `blob:` URLs, so this doesn't
        // allow starting workers from uploaded .js files.
        if self.allow_blob_workers {
            result.push_str("; worker-src blob:");
        }
    }

    fn render_svg(&self, result: &mut String) {
        // SVG images are subject to the Content Security Policy, and without a directive allowing
        // style="" inside the file the image will be rendered badly.
        result.push_str("; style-src 'self' 'unsafe-inline'");
    }
}

enum ContentType {
    Html,
    Svg,
    Other,
}

pub(crate) async fn csp_middleware(
    State(config): State<Arc<Config>>,
    requested_host: RequestedHost,
    mut req: AxumHttpRequest,
    next: Next,
) -> AxumResponse {
    let csp_report_only = config.csp_report_only;

    let mut csp = Csp::new();

    // When a request comes via crate subdomain, there are
    // some assets (images / JS / CSS) that we do access via
    // apex domain, not the subdomain.
    //
    // This has to be mentioned in the CSP policy.
    csp.apex_origin = requested_host
        .subdomain()
        .is_some()
        .then(|| requested_host.apex_domain())
        .flatten()
        .cloned();
    csp.allow_blob_workers = !config.head_scripts.is_empty();

    let csp = Arc::new(csp);
    req.extensions_mut().insert(csp.clone());

    let mut response = next.run(req).await;

    let content_type = response
        .headers()
        .get("Content-Type")
        .map(|header| header.as_bytes());

    let preset = match content_type {
        Some(b"text/html; charset=utf-8") => ContentType::Html,
        Some(b"text/svg+xml") => ContentType::Svg,
        _ => ContentType::Other,
    };

    let rendered = csp.render(preset);

    if let Some(rendered) = rendered {
        let mut headers = response.headers_mut().clone();
        headers.insert(
            // The Report-Only header tells the browser to just log CSP failures instead of
            // actually enforcing them. This is useful to check if the CSP works without
            // impacting production traffic.
            if csp_report_only {
                http::header::CONTENT_SECURITY_POLICY_REPORT_ONLY
            } else {
                http::header::CONTENT_SECURITY_POLICY
            },
            rendered
                .parse()
                .expect("rendered CSP could not be parsed into header value"),
        );
        *response.headers_mut() = headers;
    }

    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    #[test]
    fn test_random_nonce() {
        let csp1 = Csp::new();
        let csp2 = Csp::new();
        assert_ne!(csp1.nonce(), csp2.nonce());
    }

    #[test]
    fn test_csp_suppressed() {
        let csp = Csp::new();
        csp.suppress(true);

        assert!(csp.render(ContentType::Other).is_none());
        assert!(csp.render(ContentType::Html).is_none());
        assert!(csp.render(ContentType::Svg).is_none());
    }

    #[test]
    fn test_csp_other() {
        let csp = Csp::new();
        assert_eq!(
            Some("default-src 'none'; base-uri 'none'; img-src 'self' https:".into()),
            csp.render(ContentType::Other)
        );
    }

    #[test]
    fn test_csp_svg() {
        let csp = Csp::new();
        assert_eq!(
            Some(
                "default-src 'none'; base-uri 'none'; img-src 'self' https:; \
                 style-src 'self' 'unsafe-inline'"
                    .into()
            ),
            csp.render(ContentType::Svg)
        );
    }

    #[test]
    fn test_csp_frame_origins() {
        let csp = Csp::new();
        assert!(!csp.render(ContentType::Html).unwrap().contains("frame-src"));

        let url = "https://app.datadoghq.com/graph/embed?token=test"
            .parse()
            .unwrap();
        csp.allow_frame(&url);
        csp.allow_frame(&url);
        csp.allow_frame(&"https://example.com:8443/graph".parse().unwrap());
        assert!(
            csp.render(ContentType::Html)
                .unwrap()
                .contains("; frame-src https://app.datadoghq.com https://example.com:8443;")
        );
        assert!(!csp.render(ContentType::Svg).unwrap().contains("frame-src"));
        assert!(
            !csp.render(ContentType::Other)
                .unwrap()
                .contains("frame-src")
        );
    }

    #[test]
    fn test_csp_html() {
        let csp = Csp::new();
        assert_eq!(
            Some(format!(
                "default-src 'none'; base-uri 'none'; img-src 'self' https:; \
                 style-src 'self'; font-src 'self'; connect-src 'self'; script-src 'nonce-{}'",
                csp.nonce()
            )),
            csp.render(ContentType::Html)
        );
    }

    #[test_case(true)]
    #[test_case(false)]
    fn test_csp_blob_workers(allowed: bool) {
        let mut csp = Csp::new();
        csp.allow_blob_workers = allowed;
        assert_eq!(
            csp.render(ContentType::Html)
                .unwrap()
                .contains("; worker-src blob:"),
            allowed
        );
    }
}
