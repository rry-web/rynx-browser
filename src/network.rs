use crate::constants::{
    BROWSING_TIMEOUT_SECS, DOWNLOAD_TIMEOUT_SECS, I2P_PROXY_URL, I2P_USER_AGENT, JUMP_SERVICES, MAX_REDIRECTS,
    SAFARI_ACCEPT, SAFARI_ACCEPT_ENCODING, SAFARI_ACCEPT_LANGUAGE, USER_AGENT,
};
use reqwest::{Client, StatusCode};
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::mpsc;
use url::{Host, Url};

pub enum NetworkResponse {
    Success(usize, String, String, String, PageKind), // tab_id, title, body, final URL, kind
    Error(usize, String),
    Loading(usize),
    Info(usize, String),
    // Variant for downloads
    DownloadProgress(usize, u64, Option<u64>),
    DownloadFinished(usize, String), // tab_id, filename
    DownloadError(usize, String),    // tab_id, message; leaves the page untouched
    /// A page laid out by a background render: tab_id, content version it was made from
    Rendered(usize, u64, Box<crate::renderer::RenderedPage>),
    /// A server's tools: tab_id, the tools page address, server, tools
    ToolsListed(usize, String, String, Result<Vec<crate::mcp::Tool>, String>),
    /// A tool finished: tab_id, server, tool title, result
    ToolFinished(usize, String, String, Result<serde_json::Value, String>),
    /// An update check finished: tab_id, whether the user asked, the newer release (if any)
    UpdateChecked(usize, bool, Result<Option<crate::update::Release>, String>),
    /// An update was downloaded and checked (its version), or not: tab_id
    UpdateDownloaded(usize, Result<String, String>),
    /// What the I2P router's console says (None: it didn't answer)
    RouterProgress(Option<crate::i2pd::Progress>),
    /// An image was fetched and decoded (or failed): tab_id, address, image
    ImageLoaded(usize, String, Result<std::sync::Arc<image::DynamicImage>, String>),
}

/// A fetched page, ready to show
#[derive(Clone, Debug, PartialEq)]
pub struct Page {
    pub title: String,
    pub body: String,
    /// Where it was finally loaded from, after redirects
    pub url: String,
    pub kind: PageKind,
}

/// How a page's body is shown
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PageKind {
    Html,
    /// Plain text, JSON, source code...: shown as text with its lines kept
    PlainText,
}

/// What a response's Content-Type says it holds
#[derive(Debug, PartialEq)]
pub enum ContentClass {
    Html,
    Text,
    /// Not displayable as a page (images, PDFs, archives); carries the MIME type
    Binary(String),
}

/// The cryptography behind every TLS connection: ring, which is Rust and assembly. rustls marks
/// it deprecated because it has no post-quantum key exchange; that needs aws-lc-rs, a C library
/// rynx has kept out so far (see ech.rs).
#[allow(deprecated)]
pub fn crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

pub fn classify_content_type(content_type: Option<&str>) -> ContentClass {
    let mime = content_type.and_then(|ct| ct.split(';').next()).unwrap_or("").trim().to_ascii_lowercase();
    match mime.as_str() {
        // A missing type is treated as HTML, as before
        "" | "text/html" | "application/xhtml+xml" => ContentClass::Html,
        m if m.starts_with("text/") => ContentClass::Text,
        "application/json"
        | "application/xml"
        | "application/javascript"
        | "application/ecmascript"
        | "application/x-javascript"
        | "application/x-sh"
        | "application/toml"
        | "application/yaml"
        | "application/x-yaml"
        | "application/sql" => ContentClass::Text,
        m if m.ends_with("+json") || m.ends_with("+xml") => ContentClass::Text,
        _ => ContentClass::Binary(mime),
    }
}

/// Escape text for inclusion in generated HTML, so it can't inject markup or links
pub fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

/// A short name for a page that has no <title>: its file name, or else its host
pub fn title_from_url(url: &str) -> String {
    let Ok(parsed) = Url::parse(url) else {
        return url.to_string();
    };
    let segment = parsed
        .path_segments()
        .and_then(|mut segments| segments.rfind(|s| !s.is_empty()))
        .map(|s| percent_encoding::percent_decode_str(s).decode_utf8_lossy().into_owned());
    segment.or_else(|| parsed.host_str().map(str::to_string)).unwrap_or_else(|| url.to_string())
}

fn format_size(bytes: u64) -> String {
    const UNITS: &[&str] = &["bytes", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{} bytes", bytes) } else { format!("{:.1} {}", size, UNITS[unit]) }
}

/// A page standing in for a file that can't be shown, offering it for download.
/// Returns (title, html).
pub fn binary_notice_page(url: &str, mime: &str, size: Option<u64>) -> (String, String) {
    let name = title_from_url(url);
    let size = size.map(|s| format!(", {}", format_size(s))).unwrap_or_default();
    let html = format!(
        "<h1>{name}</h1><p>This is a <b>{mime}</b> file{size}, which can't be shown as a page.</p>\
         <p><a href=\"{url}\">Download {name}</a></p>\
         <p>Select the link and press <b>d</b> to save it to your Downloads folder.</p>",
        name = escape_html(&name),
        mime = escape_html(mime),
        size = escape_html(&size),
        url = escape_html(url),
    );
    (name, html)
}

/// The #fragment of a URL, if it has one
pub fn fragment_of(url: &str) -> Option<String> {
    Url::parse(url).ok()?.fragment().map(str::to_string)
}

/// The scheme of a link the browser can't open (mailto:, javascript:, file:, data:, ...).
/// Such links used to be treated as typed text, leaking them to unrelated hosts or search.
pub fn unsupported_link_scheme(url: &str) -> Option<String> {
    let scheme = Url::parse(url).ok()?.scheme().to_string();
    (!matches!(scheme.as_str(), "http" | "https" | "gemini" | "gopher" | crate::reticulum::SCHEME)).then_some(scheme)
}

/// Whether `url` uses one of the small-web protocols (Gemini or Gopher) rather than the web
pub fn is_small_web(url: &str) -> bool {
    url.starts_with("gemini://") || url.starts_with("gopher://")
}

/// Whether `url` is on this machine or the local network (localhost, 127.x, 10.x, 192.168.x,
/// link-local and similar addresses)
pub fn is_local_network_url(url: &str) -> bool {
    Url::parse(url).is_ok_and(|u| is_local_network_host(&u))
}

/// The real site of an address that hides it behind a user name or password:
/// "evil.example" for https://paypal.com@evil.example/. None for ordinary addresses.
pub fn hidden_destination(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    if parsed.username().is_empty() && parsed.password().is_none() {
        return None;
    }
    parsed.host_str().map(str::to_string)
}

/// `url` without any user name or password, e.g. before it's written to disk
pub fn without_credentials(url: &str) -> String {
    match Url::parse(url) {
        Ok(mut parsed) if !parsed.username().is_empty() || parsed.password().is_some() => {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.to_string()
        }
        _ => url.to_string(),
    }
}

/// `url` with any password replaced by dots, for showing on screen
pub fn mask_password(url: &str) -> String {
    match Url::parse(url) {
        Ok(mut parsed) if parsed.password().is_some() => {
            let _ = parsed.set_password(Some("••••"));
            // The dots are percent-encoded in the serialized URL; show them as dots
            parsed.to_string().replacen("%E2%80%A2%E2%80%A2%E2%80%A2%E2%80%A2", "••••", 1)
        }
        _ => url.to_string(),
    }
}

/// Resolve relative URLs against a base URL
pub fn resolve_url(base: &str, target: &str) -> String {
    // If target is already a full URL (e.g. https://google.com), return it immediately
    if let Ok(url) = Url::parse(target) {
        return url.to_string();
    }

    // Handle internal pages or empty bases
    if base.is_empty() || base.starts_with("about:") || base == "New Tab" {
        // If we are on a help page, relative links can't be resolved,
        // so we treat the target as a potential new absolute URL or search query.
        return target.to_string();
    }

    // Try standard joining
    match Url::parse(base) {
        Ok(base_url) => {
            match base_url.join(target) {
                Ok(joined) => joined.to_string(),
                Err(_) => target.to_string(), // Fallback to target string if join fails
            }
        }
        Err(_) => target.to_string(), // Fallback if base is unparseable
    }
}

pub struct NetworkManager {
    client: Client,
    i2p_client: Client,
    download_client: Client,
    i2p_download_client: Client,
    /// Separate, so a site can't link clearweb and I2P browsing
    clearweb_cookies: std::sync::Arc<crate::cookies::Jar>,
    i2p_cookies: std::sync::Arc<crate::cookies::Jar>,
}

impl NetworkManager {
    /// Private helper method to build a reqwest client with consistent configuration
    fn build_client(
        user_agent: &str,
        timeout: Duration,
        use_proxy: bool,
        proxy_url: &str,
        cookies: &std::sync::Arc<crate::cookies::Jar>,
    ) -> Result<Client, Box<dyn std::error::Error + Send + Sync>> {
        let tls = Self::tls_config(!use_proxy)?;
        Ok(Self::client_builder(user_agent, use_proxy, proxy_url, cookies, tls)?.timeout(timeout).build()?)
    }

    /// A client like the clearweb browsing client, whose connections encrypt the site's name to its
    /// ECH key. Without a timeout for the whole response, as it also downloads: one for
    /// connecting, and one for the server going quiet.
    fn ech_client(
        user_agent: &str,
        cookies: &std::sync::Arc<crate::cookies::Jar>,
        key: &[u8],
    ) -> Result<Client, Box<dyn std::error::Error + Send + Sync>> {
        let tls = crate::ech::tls_config(key)?;
        let quiet = Duration::from_secs(BROWSING_TIMEOUT_SECS);
        Ok(Self::client_builder(user_agent, false, "", cookies, tls)?
            .connect_timeout(quiet)
            .read_timeout(quiet)
            .build()?)
    }

    fn client_builder(
        user_agent: &str,
        use_proxy: bool,
        proxy_url: &str,
        cookies: &std::sync::Arc<crate::cookies::Jar>,
        tls: rustls::ClientConfig,
    ) -> Result<reqwest::ClientBuilder, Box<dyn std::error::Error + Send + Sync>> {
        // The only cookies kept are Anubis's bot-check passes and those of sites you allow
        let mut builder = Client::builder().user_agent(user_agent).cookie_provider(std::sync::Arc::clone(cookies));
        // Introducing itself as Safari, rynx sends Safari's other headers too, so the request
        // doesn't give it away (a request's own headers, like an image's Accept, replace these).
        // Responses are still decompressed: reqwest does that whatever asked for it.
        if !use_proxy && user_agent == USER_AGENT {
            builder = builder.default_headers(safari_headers());
        }

        // The OS verifier fetches revocation data directly, outside the I2P proxy, which would
        // reveal the site being visited; I2P clients use the bundled webpki roots instead
        builder = builder.use_preconfigured_tls(tls);

        if use_proxy {
            // Every request, https:// as well as http:// (Proxy::http would send https:// straight
            // to the clearweb, around I2P): https:// goes to the router as CONNECT, for its outproxy.
            // Except addresses on this computer, like the router's own console, which the proxy can't
            // reach and which never leave the machine; links from sites can't lead to them
            // (App::reject_unsupported_link)
            let proxy_url = Url::parse(proxy_url)?;
            let proxy = reqwest::Proxy::custom(move |url| (!is_loopback_host(url)).then(|| proxy_url.clone()));
            builder = builder.proxy(proxy);
            // A new connection to the router for each request: the router closes one when the I2P
            // stream behind it ends, often just as the next request goes out on it ("connection
            // closed before message completed"). The router is on this computer, so connecting
            // costs nothing; its tunnels are what's slow, and it keeps those.
            builder = builder.pool_max_idle_per_host(0);
        }

        // A proxy in the system's settings (or HTTPS_PROXY and the like) looks names up itself,
        // past rynx's check for public names pointing at the local network, and past encrypted
        // DNS; so it isn't used unless the system_proxy setting asks for it
        if !use_proxy && !SYSTEM_PROXY.load(std::sync::atomic::Ordering::Relaxed) {
            builder = builder.no_proxy();
        }

        // Names are looked up by rynx, refusing public names that point at the local network
        // (through the I2P proxy, the proxy looks them up instead)
        if !use_proxy {
            builder = builder.dns_resolver(std::sync::Arc::new(crate::dns::Resolver));
        }

        // Redirects are followed by get_following_redirects so every hop is checked and upgraded
        builder = builder.redirect(reqwest::redirect::Policy::none());

        Ok(builder)
    }

    /// TLS settings for every client. With `use_os_verifier`, certificates are checked by the
    /// operating system, which uses its own trust store (kept current by OS updates) and, on macOS
    /// and Windows, checks revocation. Otherwise they're checked against the bundled webpki roots.
    /// reqwest uses the config as-is, so the TLS 1.2 minimum and ALPN are set here.
    pub(crate) fn tls_config(
        use_os_verifier: bool,
    ) -> Result<rustls::ClientConfig, Box<dyn std::error::Error + Send + Sync>> {
        use rustls_platform_verifier::BuilderVerifierExt;

        let provider = std::sync::Arc::new(crypto_provider());
        let builder = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])?;
        let mut config = if use_os_verifier {
            builder.with_platform_verifier()?.with_no_client_auth()
        } else {
            let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            builder.with_root_certificates(roots).with_no_client_auth()
        };
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(config)
    }

    pub fn new() -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        Self::with_i2p_proxy(I2P_PROXY_URL)
    }

    /// Clients for browsing and downloading, with I2P traffic sent through `i2p_proxy`
    pub fn with_i2p_proxy(i2p_proxy: &str) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        Self::with_settings(i2p_proxy, USER_AGENT)
    }

    /// Clients introducing themselves as `user_agent` on the clearweb, with I2P traffic sent
    /// through `i2p_proxy`
    pub fn with_settings(i2p_proxy: &str, user_agent: &str) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        Self::with_cookies(i2p_proxy, user_agent, std::sync::Arc::default(), std::sync::Arc::default())
    }

    /// with_settings, keeping the cookies of clients made before (when settings change)
    pub fn with_cookies(
        i2p_proxy: &str,
        user_agent: &str,
        clearweb_cookies: std::sync::Arc<crate::cookies::Jar>,
        i2p_cookies: std::sync::Arc<crate::cookies::Jar>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        // Our clients carry their own TLS config, but a reqwest Client built without one panics
        // when no process-wide crypto provider is installed. Already-installed is fine.
        let _ = crypto_provider().install_default();

        // Create all four clients using the build_client helper method
        let client = Self::build_client(
            user_agent,
            Duration::from_secs(BROWSING_TIMEOUT_SECS),
            false,
            i2p_proxy,
            &clearweb_cookies,
        )?;
        let i2p_client = Self::build_client(
            I2P_USER_AGENT,
            Duration::from_secs(BROWSING_TIMEOUT_SECS),
            true,
            i2p_proxy,
            &i2p_cookies,
        )?;
        let download_client = Self::build_client(
            user_agent,
            Duration::from_secs(DOWNLOAD_TIMEOUT_SECS),
            false,
            i2p_proxy,
            &clearweb_cookies,
        )?;
        let i2p_download_client = Self::build_client(
            I2P_USER_AGENT,
            Duration::from_secs(DOWNLOAD_TIMEOUT_SECS),
            true,
            i2p_proxy,
            &i2p_cookies,
        )?;

        // Clearweb clients for sites with ECH keys are made like the browsing client, as needed
        *ECH_CLIENTS.lock().unwrap_or_else(|e| e.into_inner()) = Some(EchClients {
            user_agent: user_agent.to_string(),
            cookies: clearweb_cookies.clone(),
            clients: HashMap::new(),
        });

        Ok(Self { client, i2p_client, download_client, i2p_download_client, clearweb_cookies, i2p_cookies })
    }

    /// The cookies for the clearweb or I2P
    pub fn cookies(&self, i2p_mode: bool) -> &std::sync::Arc<crate::cookies::Jar> {
        if i2p_mode { &self.i2p_cookies } else { &self.clearweb_cookies }
    }

    pub fn get_client(&self, i2p_mode: bool) -> &Client {
        if i2p_mode { &self.i2p_client } else { &self.client }
    }

    pub fn get_download_client(&self, i2p_mode: bool) -> &Client {
        if i2p_mode { &self.i2p_download_client } else { &self.download_client }
    }
}

/// The URL's host, with IP addresses recognised for every scheme. For schemes other than the
/// web's (gopher://, gemini://), the url crate keeps hosts like 127.0.0.1, or its disguises like
/// 2130706433, as plain names.
fn host_of(url: &Url) -> Option<Host<String>> {
    match url.host()? {
        Host::Domain(d) => Some(Host::parse(d).unwrap_or_else(|_| Host::Domain(d.to_string()))),
        host => Some(host.to_owned()),
    }
}

/// Whether `url` is on this computer: localhost or a loopback address
pub fn is_loopback_url(url: &str) -> bool {
    Url::parse(url).is_ok_and(|u| is_loopback_host(&u))
}

/// Loopback hosts, which are reachable over plain HTTP for local development, and directly in I2P
/// mode
fn is_loopback_host(url: &Url) -> bool {
    match host_of(url) {
        Some(Host::Domain(d)) => d.eq_ignore_ascii_case("localhost") || d.to_ascii_lowercase().ends_with(".localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Hosts on this machine or the local network, which a public page must not redirect into
fn is_local_network_host(url: &Url) -> bool {
    if is_loopback_host(url) {
        return true;
    }
    match host_of(url) {
        Some(Host::Ipv4(ip)) => crate::dns::is_local_address(ip.into()),
        Some(Host::Ipv6(ip)) => crate::dns::is_local_address(ip.into()),
        // Names that are local by their form (printer.local, router.lan, a single word); .i2p
        // names are I2P sites, not local ones
        Some(Host::Domain(name)) => crate::dns::is_local_name(&name) && !name.ends_with(".i2p"),
        None => false,
    }
}

fn is_i2p_host(url: &Url) -> bool {
    url.host_str().is_some_and(|h| h.ends_with(".i2p"))
}

/// Upgrade http:// to https:// for clearweb hosts. Loopback addresses and .i2p sites stay on
/// http, and nothing is upgraded in I2P mode, where traffic goes through the I2P proxy.
pub fn enforce_https(url: &str, i2p_mode: bool) -> String {
    match Url::parse(url) {
        Ok(mut parsed)
            if !i2p_mode && parsed.scheme() == "http" && !is_i2p_host(&parsed) && !is_loopback_host(&parsed) =>
        {
            // Only the scheme changes; set_scheme between http and https always succeeds
            let _ = parsed.set_scheme("https");
            parsed.to_string()
        }
        _ => url.to_string(),
    }
}

/// Reject redirects to non-web schemes, or from a public site into the local network (SSRF)
pub fn check_redirect(from: &Url, to: &Url) -> Result<(), String> {
    if to.scheme() != "http" && to.scheme() != "https" {
        return Err(format!("Blocked redirect to unsupported scheme: {}", to.scheme()));
    }
    if is_local_network_host(to) && !is_local_network_host(from) {
        return Err("Blocked redirect to local network (SSRF Protection)".to_string());
    }
    Ok(())
}

/// Why a request failed: the end of the error's chain (a refused name, a refused connection),
/// which reqwest's own message ("error sending request for url (...)") leaves out, then the
/// address tried (after a redirect, not the one in the address bar)
pub fn request_error(error: &reqwest::Error) -> String {
    let mut cause = None;
    let mut source = std::error::Error::source(error);
    while let Some(next) = source {
        cause = Some(next.to_string());
        source = next.source();
    }
    let cause = match cause {
        Some(cause) if error.is_timeout() => format!("timed out: {}", cause),
        Some(cause) => cause,
        None => return error.to_string(),
    };
    match error.url() {
        Some(url) => format!("{} ({})", cause, url),
        None => cause,
    }
}

/// GET a URL, following redirects manually so every hop is upgraded to HTTPS and SSRF-checked
/// The headers Safari sends with every page request, besides its identity
fn safari_headers() -> reqwest::header::HeaderMap {
    use reqwest::header::{ACCEPT, ACCEPT_ENCODING, ACCEPT_LANGUAGE, HeaderMap, HeaderValue};
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static(SAFARI_ACCEPT));
    headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static(SAFARI_ACCEPT_LANGUAGE));
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static(SAFARI_ACCEPT_ENCODING));
    headers
}

pub async fn get_following_redirects(client: &Client, url: &str, i2p_mode: bool) -> Result<reqwest::Response, String> {
    send_following_redirects(client, url, i2p_mode, None).await
}

/// GET a URL, or POST a form body to it, following redirects like get_following_redirects. A
/// redirect turns a POST into a GET (as browsers do), except 307/308, which repeat the POST.
pub async fn send_following_redirects(
    client: &Client,
    url: &str,
    i2p_mode: bool,
    form_body: Option<String>,
) -> Result<reqwest::Response, String> {
    send_with_headers(client, url, i2p_mode, form_body, reqwest::header::HeaderMap::new()).await
}

/// What the clearweb clients are made with, and the clients made for sites with ECH keys
struct EchClients {
    user_agent: String,
    cookies: std::sync::Arc<crate::cookies::Jar>,
    clients: HashMap<String, Client>,
}

/// Whether the system's proxy is used on the clearweb (the system_proxy setting)
static SYSTEM_PROXY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Use the system's proxy settings on the clearweb, or not; for clients made from now on
pub fn use_system_proxy(on: bool) {
    SYSTEM_PROXY.store(on, std::sync::atomic::Ordering::Relaxed);
}

static ECH_CLIENTS: std::sync::Mutex<Option<EchClients>> = std::sync::Mutex::new(None);

/// A client encrypting `url`'s site name with ECH, if names are looked up over encrypted DNS and
/// the site publishes a key
async fn ech_client_for(url: &Url) -> Option<Client> {
    let host = url.host_str()?.to_ascii_lowercase();
    if url.scheme() != "https" || url.port_or_known_default() != Some(443) || is_local_network_host(url) {
        return None;
    }
    let key = crate::ech::key_for(&host).await?;
    let mut ech = ECH_CLIENTS.lock().unwrap_or_else(|e| e.into_inner());
    let ech = ech.as_mut()?;
    if let Some(client) = ech.clients.get(&host) {
        return Some(client.clone());
    }
    let client = NetworkManager::ech_client(&ech.user_agent, &ech.cookies, &key).ok()?;
    ech.clients.insert(host, client.clone());
    Some(client)
}

/// Stop using ECH for `url`'s site, after it refused its key
fn forget_ech(url: &Url) {
    if let Some(host) = url.host_str() {
        crate::ech::forget(host);
        if let Some(ech) = ECH_CLIENTS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            ech.clients.remove(&host.to_ascii_lowercase());
        }
    }
}

/// Whether a request failed because the server refused the ECH key
fn refused_ech(error: &reqwest::Error) -> bool {
    let mut source: Option<&dyn std::error::Error> = Some(error);
    while let Some(e) = source {
        if format!("{:?}", e).contains("EncryptedClientHello") {
            return true;
        }
        source = e.source();
    }
    false
}

/// send_following_redirects with extra request headers on each hop (e.g. If-None-Match, to ask
/// whether a cached page changed)
pub async fn send_with_headers(
    client: &Client,
    url: &str,
    i2p_mode: bool,
    mut form_body: Option<String>,
    mut headers: reqwest::header::HeaderMap,
) -> Result<reqwest::Response, String> {
    let mut current = Url::parse(&enforce_https(url, i2p_mode)).map_err(|e| format!("Invalid URL: {}", e))?;
    for _ in 0..=MAX_REDIRECTS {
        // Without the I2P proxy the name would be looked up through ordinary DNS, telling the
        // resolver which eepsite is being visited
        if !i2p_mode && is_i2p_host(&current) {
            return Err("Enable I2P mode (press p) to visit .i2p sites".to_string());
        }
        // The Reticulum bridge answers only rynx
        if crate::reticulum::is_bridge(&current) {
            headers.insert(crate::reticulum::BRIDGE_HEADER, reqwest::header::HeaderValue::from_static("1"));
        }
        let request = |client: &Client| {
            match &form_body {
                Some(body) => client
                    .post(current.clone())
                    .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(body.clone()),
                None => client.get(current.clone()),
            }
            .headers(headers.clone())
        };
        // The site's name encrypted with ECH where it publishes a key (with encrypted DNS). A site
        // refusing its key is reached as before: its name shows, as it would in other browsers.
        let ech = if i2p_mode { None } else { ech_client_for(&current).await };
        let response = match ech {
            Some(ech) => match request(&ech).send().await {
                Ok(response) => response,
                Err(e) if refused_ech(&e) => {
                    forget_ech(&current);
                    request(client).send().await.map_err(|e| request_error(&e))?
                }
                Err(e) => return Err(request_error(&e)),
            },
            None => request(client).send().await.map_err(|e| request_error(&e))?,
        };
        // A 3xx without Location (e.g. 304) is returned as-is
        let location = match response.headers().get(reqwest::header::LOCATION) {
            Some(location) if response.status().is_redirection() => location,
            _ => return Ok(response),
        };
        let location = location.to_str().map_err(|_| "Redirect location is not valid text".to_string())?;
        let next = current.join(location).map_err(|e| format!("Invalid redirect location: {}", e))?;
        let next = Url::parse(&enforce_https(next.as_str(), i2p_mode))
            .map_err(|e| format!("Invalid redirect location: {}", e))?;
        check_redirect(&current, &next)?;
        if !matches!(response.status().as_u16(), 307 | 308) {
            form_body = None;
        }
        // A Referer never follows a redirect to another site
        if next.origin() != current.origin() {
            headers.remove(reqwest::header::REFERER);
        }
        current = next;
    }
    Err("Too many redirects".to_string())
}

/// Whether `url` is an I2P address helper link for `host` (http://host/?i2paddresshelper=...),
/// which teaches the router the name's address once you confirm it
pub fn is_address_helper(url: &Url, host: &str) -> bool {
    url.host_str() == Some(host) && url.query_pairs().any(|(key, _)| key == "i2paddresshelper")
}

/// Jump services only know I2P addresses, so only consult them for .i2p sites in I2P mode
pub fn should_attempt_jump(use_i2p: bool, domain: &str, status: StatusCode) -> bool {
    use_i2p
        && domain.ends_with(".i2p")
        && (status == StatusCode::INTERNAL_SERVER_ERROR || status == StatusCode::SERVICE_UNAVAILABLE)
}

pub async fn attempt_jump(
    client: &Client,
    target_domain: &str,
    tx: mpsc::Sender<NetworkResponse>,
    id: usize,
) -> Result<reqwest::Response, Box<dyn std::error::Error + Send + Sync>> {
    attempt_jump_with(client, JUMP_SERVICES, target_domain, tx, id).await
}

/// Try each jump service in order, moving on when one is unreachable or has no entry
pub async fn attempt_jump_with(
    client: &Client,
    services: &[&str],
    target_domain: &str,
    tx: mpsc::Sender<NetworkResponse>,
    id: usize,
) -> Result<reqwest::Response, Box<dyn std::error::Error + Send + Sync>> {
    let _ = tx.send(NetworkResponse::Info(id, "Address not found. Requesting Jump Helper...".to_string())).await;
    for service in services {
        let jump_url = service.replace("{}", target_domain);
        let host = Url::parse(&jump_url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default();
        let _ = tx.send(NetworkResponse::Info(id, format!("Contacting jump service: {}", host))).await;
        match get_following_redirects(client, &jump_url, true).await {
            // A page from the service (usually with the name's address helper link), or, when it
            // sent us to the helper link, the router's page asking to confirm adding the name
            Ok(response) if response.status() == StatusCode::OK || is_address_helper(response.url(), target_domain) => {
                return Ok(response);
            }
            // Unreachable or no entry; try the next service
            Ok(_) | Err(_) => continue,
        }
    }
    Err("All jump services failed.".into())
}

/// The charset parameter of a Content-Type header, e.g. "text/html; charset=ISO-8859-1"
fn charset_from_content_type(content_type: &str) -> Option<&str> {
    content_type.split(';').skip(1).find_map(|param| {
        let (name, value) = param.split_once('=')?;
        name.trim().eq_ignore_ascii_case("charset").then(|| value.trim().trim_matches('"'))
    })
}

/// Read a response body as text without buffering more than `limit` bytes. Content-Length
/// can't enforce this: it is absent for chunked responses and for compressed ones, where a
/// small download can expand enormously. Decodes using the declared charset, like resp.text().
pub async fn read_text_limited(mut resp: reqwest::Response, limit: u64) -> Result<String, String> {
    let encoding = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(charset_from_content_type)
        .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
        .unwrap_or(encoding_rs::UTF_8);

    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if (body.len() + chunk.len()) as u64 > limit {
            return Err(format!("Page too large (over {} MB)", limit / (1024 * 1024)));
        }
        body.extend_from_slice(&chunk);
    }
    // decode() also honours a byte order mark, as resp.text() does
    let (text, _, _) = encoding.decode(&body);
    Ok(text.into_owned())
}

/// Read a response's body as bytes, up to `limit`
pub async fn read_bytes_limited(mut resp: reqwest::Response, limit: u64) -> Result<Vec<u8>, String> {
    if resp.content_length().is_some_and(|len| len > limit) {
        return Err(format!("File too large (over {} MB)", limit / (1024 * 1024)));
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if (body.len() + chunk.len()) as u64 > limit {
            return Err(format!("File too large (over {} MB)", limit / (1024 * 1024)));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Detects file extensions based on magic bytes (file signatures)
pub fn sniff_extension(h: &[u8]) -> Option<&'static str> {
    if h.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
        Some("png")
    } else if h.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if h.starts_with(&[0x25, 0x50, 0x44, 0x46]) {
        Some("pdf")
    } else if h.starts_with(&[0x50, 0x4B, 0x03, 0x04]) {
        Some("zip")
    } else if h.starts_with(&[0x4D, 0x5A]) {
        Some("exe")
    } else if h.starts_with(b"GIF8") {
        Some("gif")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::NetworkManager;

    /// A client with the I2P clients' TLS config but no proxy, so it can be checked without a router
    fn bundled_roots_client() -> reqwest::Client {
        reqwest::Client::builder().use_preconfigured_tls(NetworkManager::tls_config(false).unwrap()).build().unwrap()
    }

    // Live checks: run with `cargo test --lib -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn i2p_tls_config_connects_over_http2() {
        let resp = bundled_roots_client().get("https://www.rust-lang.org/").send().await.unwrap();
        assert_eq!(resp.version(), reqwest::Version::HTTP_2);
    }

    #[tokio::test]
    #[ignore]
    async fn i2p_tls_config_rejects_bad_certificates_and_old_tls() {
        let client = bundled_roots_client();
        for url in [
            "https://expired.badssl.com/",
            "https://self-signed.badssl.com/",
            "https://wrong.host.badssl.com/",
            "https://tls-v1-1.badssl.com:1011/",
        ] {
            assert!(client.get(url).send().await.is_err(), "{url} was accepted");
        }
    }
}
