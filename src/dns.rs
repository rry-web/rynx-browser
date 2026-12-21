//! Looking up names, refusing public names that point at this computer or the local network.
//!
//! A page can't send the browser to a local address directly (links, redirects, images and forms
//! from public pages to 192.168.x and the like are blocked), but a public name can point at one:
//! evil.example's DNS can answer 192.168.1.1, or answer differently a second time (DNS
//! rebinding). So every name is looked up here, at connection time, and a public name whose
//! addresses include a local one is refused. The connection then goes to exactly the addresses
//! checked, so a changed answer can't slip in between.
//!
//! Names that are local by their form (localhost, printer.local, router.lan, nas.home.arpa,
//! *.internal, single-word names) are looked up as usual: opening them yourself works, and public
//! pages can't send you to them (network::is_local_network_url covers them). Names on a company
//! network that point at internal addresses can be allowed with the local_names setting.
//!
//! With the dns setting, other names are looked up over encrypted DNS (DNS over HTTPS) instead of
//! the system's resolver, so the network and its DNS server don't see or change them; there's no
//! falling back to the system's, which would show them after all. Local names still go to the
//! system, since only it knows them.
//!
//! Some networks block one provider and not another (a university's blocked Quad9 and let
//! Cloudflare through). When the chosen provider is one of the built-in ones and it
//! can't be reached, the others are tried in turn, encrypted as well; the first that answers is
//! used from then on (the chosen one is tried again after a while, for the next network), and the
//! status line says so once. A provider of your own (an address) is the only one used.

use hickory_resolver::TokioResolver;
use hickory_resolver::config::{NameServerConfig, ResolverConfig, ServerGroup};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, RwLock};

/// Names are looked up encrypted through Quad9 unless the dns setting says otherwise: a
/// non-profit, in Switzerland, that keeps no addresses of who asks
pub const DEFAULT_DNS: &str = "quad9";

/// Encrypted DNS providers to choose from: (setting value, name, servers). Also the order the
/// others are tried in when the chosen one can't be reached.
pub const DNS_PROVIDERS: &[(&str, &str, ServerGroup<'static>)] = &[
    ("quad9", "Quad9 (Switzerland, non-profit, blocks malware domains)", hickory_resolver::config::QUAD9),
    ("cloudflare", "Cloudflare (1.1.1.1)", hickory_resolver::config::CLOUDFLARE),
];

/// Mullvad's encrypted DNS, a provider until it closed on 2 November 2026: a setting naming it
/// is read as Quad9's, which Mullvad sends its own users to
pub const CLOSED_PROVIDER: &str = "mullvad";

/// The longest a provider is waited for before the next is asked (a blocked one never answers;
/// an answer normally comes well within this). Its own servers share it.
const PROVIDER_WAIT: std::time::Duration = std::time::Duration::from_secs(4);

/// How long a provider that answered in place of the chosen one is kept before the chosen one is
/// tried again (the network may have changed)
const RETRY_CHOSEN: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// The encrypted DNS in use: the setting's value, the providers to try in turn (the setting's
/// first), their resolvers, made on first use (a custom provider's own name is looked up then,
/// through the system, once), and the one answering
struct Encrypted {
    setting: String,
    providers: Vec<String>,
    resolvers: Vec<tokio::sync::OnceCell<Result<Arc<TokioResolver>, String>>>,
    /// The provider that last answered (its place in `providers`), and since when, if it isn't the
    /// chosen one
    answering: std::sync::Mutex<(usize, Option<std::time::Instant>)>,
}

impl Encrypted {
    fn new(setting: &str, providers: Vec<String>) -> Encrypted {
        Encrypted {
            setting: setting.to_string(),
            resolvers: providers.iter().map(|_| tokio::sync::OnceCell::new()).collect(),
            providers,
            answering: std::sync::Mutex::new((0, None)),
        }
    }

    async fn resolver(&self, index: usize) -> Result<Arc<TokioResolver>, String> {
        self.resolvers[index].get_or_init(|| make_resolver(self.providers[index].clone())).await.clone()
    }

    /// The providers to ask, in turn: the one answering, then the rest in order
    fn order(&self, now: std::time::Instant) -> Vec<usize> {
        let (answering, since) = *self.answering.lock().unwrap_or_else(|e| e.into_inner());
        let first = if since.is_some_and(|since| now.duration_since(since) >= RETRY_CHOSEN) { 0 } else { answering };
        std::iter::once(first).chain((0..self.providers.len()).filter(|&i| i != first)).collect()
    }

    /// Provider `index` answered: kept for the next lookups. Taking over from the chosen one is
    /// said in the status line, once.
    fn answered(&self, index: usize, now: std::time::Instant) {
        let mut answering = self.answering.lock().unwrap_or_else(|e| e.into_inner());
        if answering.0 == index && (index == 0 || answering.1.is_some()) {
            if index != 0 && answering.1.is_some_and(|since| now.duration_since(since) >= RETRY_CHOSEN) {
                // The chosen one was tried again and still didn't answer: kept a while longer
                answering.1 = Some(now);
            }
            return;
        }
        *answering = (index, (index != 0).then_some(now));
        if index != 0 {
            *NOTICE.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!(
                "{} can't be reached on this network, so names are looked up through {} (encrypted too)",
                provider_name(&self.providers[0]),
                provider_name(&self.providers[index])
            ));
        }
    }
}

/// A provider's short name ("Quad9"), or a custom provider's host
pub fn provider_name(setting: &str) -> String {
    match DNS_PROVIDERS.iter().find(|(name, ..)| *name == setting) {
        Some((_, about, _)) => about.split(" (").next().unwrap_or(about).to_string(),
        None => url::Url::parse(setting).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default(),
    }
}

/// What the status line should say about encrypted DNS, once (another provider took over)
static NOTICE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// A note for the status line about how names are being looked up, if there's a new one
pub fn take_notice() -> Option<String> {
    NOTICE.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// The providers to try for a setting: a built-in provider, then the other built-in ones; a
/// provider of your own alone
fn providers_for(setting: &str) -> Vec<String> {
    if DNS_PROVIDERS.iter().any(|(name, ..)| *name == setting) {
        std::iter::once(setting)
            .chain(DNS_PROVIDERS.iter().map(|(name, ..)| *name).filter(|name| *name != setting))
            .map(str::to_string)
            .collect()
    } else {
        vec![setting.to_string()]
    }
}

static ENCRYPTED: RwLock<Option<Arc<Encrypted>>> = RwLock::new(None);

/// Whether `value` is a dns setting: system, a provider's name, or a DNS-over-HTTPS address
pub fn is_dns_setting(value: &str) -> bool {
    value == "system"
        || DNS_PROVIDERS.iter().any(|(name, ..)| *name == value)
        || url::Url::parse(value).is_ok_and(|u| u.scheme() == "https" && u.host_str().is_some())
}

/// Look names up as the dns setting says: "system", or encrypted through a provider
pub fn use_dns(setting: &str) {
    let encrypted = (setting != "system" && is_dns_setting(setting))
        .then(|| Arc::new(Encrypted::new(setting, providers_for(setting))));
    *ENCRYPTED.write().unwrap_or_else(|e| e.into_inner()) = encrypted;
}

/// Look names up through exactly these providers, in turn (tests: one provider alone, or a
/// fallback from one that can't be reached)
#[doc(hidden)]
pub fn use_dns_providers(providers: &[&str]) {
    let providers: Vec<String> = providers.iter().map(|p| p.to_string()).collect();
    let setting = providers[0].clone();
    *ENCRYPTED.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(Encrypted::new(&setting, providers)));
}

/// The encrypted DNS provider in use, by its setting, if any
pub fn encrypted_provider() -> Option<String> {
    ENCRYPTED.read().unwrap_or_else(|e| e.into_inner()).as_ref().map(|e| e.setting.clone())
}

fn current() -> Option<Arc<Encrypted>> {
    ENCRYPTED.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Ask the encrypted DNS providers in turn, with `lookup`: the one answering first, then the
/// others when it can't be reached (each waited for at most PROVIDER_WAIT). Some(answer), None if
/// the name has no such records (an answer too, not a reason to ask another), or every provider
/// tried and why each failed.
async fn ask<T, F, Fut>(encrypted: &Encrypted, lookup: F) -> Result<Option<T>, Vec<(String, String)>>
where
    F: Fn(Arc<TokioResolver>) -> Fut,
    Fut: std::future::Future<Output = Result<T, hickory_resolver::net::NetError>>,
{
    let mut failures = Vec::new();
    for index in encrypted.order(std::time::Instant::now()) {
        let provider = provider_name(&encrypted.providers[index]);
        let resolver = match encrypted.resolver(index).await {
            Ok(resolver) => resolver,
            Err(e) => {
                failures.push((provider, e));
                continue;
            }
        };
        match tokio::time::timeout(PROVIDER_WAIT, lookup(resolver)).await {
            Ok(Ok(found)) => {
                encrypted.answered(index, std::time::Instant::now());
                return Ok(Some(found));
            }
            Ok(Err(e)) if e.is_no_records_found() => {
                encrypted.answered(index, std::time::Instant::now());
                return Ok(None);
            }
            Ok(Err(e)) => failures.push((provider, e.to_string())),
            Err(_) => failures.push((provider, String::from("no answer in time"))),
        }
    }
    Err(failures)
}

/// Look a name's addresses up encrypted
async fn lookup_encrypted(encrypted: &Encrypted, name: &str) -> Result<Vec<IpAddr>, String> {
    let fqdn = format!("{}.", name.trim_end_matches('.'));
    match ask(encrypted, |resolver| {
        let fqdn = fqdn.clone();
        async move { resolver.lookup_ip(fqdn.as_str()).await }
    })
    .await
    {
        Ok(Some(found)) => Ok(found.iter().collect()),
        Ok(None) => Err(format!("Couldn't find {}: there's no such name", name)),
        Err(failures) => {
            let names: Vec<&str> = failures.iter().map(|(p, _)| p.as_str()).collect();
            let reason = failures.first().map(|(_, e)| e.as_str()).unwrap_or("no provider");
            let tried = match names.as_slice() {
                [one] => one.to_string(),
                [rest @ .., last] => format!("{} or {}", rest.join(", "), last),
                [] => String::new(),
            };
            Err(format!(
                "Couldn't find {} through encrypted DNS ({} couldn't be reached: {}). If this network blocks \
                 encrypted DNS, or its sign-in page needs its own, choose System for DNS in settings (S)",
                name, tried, reason
            ))
        }
    }
}

/// A name's records of one type, looked up encrypted (ECH keys are in HTTPS records): None without
/// encrypted DNS, if it has none, or if no provider could be reached
pub async fn lookup_records(
    name: &str,
    record_type: hickory_resolver::proto::rr::RecordType,
) -> Option<hickory_resolver::lookup::Lookup> {
    let encrypted = current()?;
    let fqdn = format!("{}.", name.trim_end_matches('.'));
    ask(&encrypted, |resolver| {
        let fqdn = fqdn.clone();
        async move { resolver.lookup(fqdn.as_str(), record_type).await }
    })
    .await
    .ok()
    .flatten()
}

async fn make_resolver(setting: String) -> Result<Arc<TokioResolver>, String> {
    let servers: Vec<NameServerConfig> = match DNS_PROVIDERS.iter().find(|(name, ..)| *name == setting) {
        Some((_, _, group)) => group.https().collect(),
        None => {
            let url = url::Url::parse(&setting).map_err(|e| e.to_string())?;
            let host = url.host_str().ok_or("the encrypted DNS address has no host")?.to_string();
            let port = url.port_or_known_default().unwrap_or(443);
            let ips: Vec<IpAddr> = match host.trim_matches(['[', ']']).parse::<IpAddr>() {
                Ok(ip) => vec![ip],
                Err(_) => tokio::net::lookup_host((host.as_str(), port))
                    .await
                    .map_err(|e| format!("couldn't find the encrypted DNS server {}: {}", host, e))?
                    .map(|a| a.ip())
                    .collect(),
            };
            let path: Arc<str> = Arc::from(url.path());
            ips.into_iter()
                .map(|ip| {
                    let mut server = NameServerConfig::https(ip, Arc::from(host.as_str()), Some(Arc::clone(&path)));
                    for connection in &mut server.connections {
                        connection.port = port;
                    }
                    server
                })
                .collect()
        }
    };
    let config = ResolverConfig::from_name_servers(servers);
    let tls = crate::network::NetworkManager::tls_config(true).map_err(|e| e.to_string())?;
    let mut builder = TokioResolver::builder_with_config(config, Default::default()).with_tls_config(tls);
    // A blocked provider is said so in seconds, not after several long tries: the answer to
    // a name normally comes well within this
    let options = builder.options_mut();
    options.timeout = std::time::Duration::from_secs(4);
    options.attempts = 1;
    options.num_concurrent_reqs = 2;
    let resolver = builder.build().map_err(|e| e.to_string())?;
    Ok(Arc::new(resolver))
}

/// Names allowed to point at local addresses (the local_names setting), lower case
static ALLOWED: RwLock<Vec<String>> = RwLock::new(Vec::new());

/// Endings of names that are local by their form
const LOCAL_ENDINGS: &[&str] = &[".local", ".lan", ".home.arpa", ".internal", ".localdomain", ".localhost", ".home"];

/// Set the names allowed to point at local addresses (and their subdomains)
pub fn allow_local_names(names: &[String]) {
    let names = names.iter().map(|n| n.trim().trim_end_matches('.').to_ascii_lowercase()).filter(|n| !n.is_empty());
    *ALLOWED.write().unwrap_or_else(|e| e.into_inner()) = names.collect();
}

/// Whether `name` is local by its form: localhost, a single word, or a local-network ending
pub fn is_local_name(name: &str) -> bool {
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    name == "localhost"
        || (!name.contains('.') && !name.contains(':') && !name.is_empty())
        || LOCAL_ENDINGS.iter().any(|ending| name.ends_with(ending))
}

/// Whether an address is on this computer or the local network
pub fn is_local_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                // 100.64.0.0/10, carrier-grade NAT (and Tailscale)
                || (v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64)
        }
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || (first & 0xfe00) == 0xfc00 // unique local fc00::/7
                || (first & 0xffc0) == 0xfe80 // link-local fe80::/10
                || v6.to_ipv4_mapped().is_some_and(|v4| is_local_address(IpAddr::V4(v4)))
        }
    }
}

fn allowed(name: &str) -> bool {
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    ALLOWED
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|allowed| name == *allowed || name.strip_suffix(allowed.as_str()).is_some_and(|rest| rest.ends_with('.')))
}

/// Check a name's addresses: an error if a public name points at a local address
pub fn check(name: &str, addresses: &[SocketAddr]) -> Result<(), String> {
    if is_local_name(name) || allowed(name) {
        return Ok(());
    }
    match addresses.iter().find(|a| is_local_address(a.ip())) {
        Some(local) => Err(format!(
            "{} points at {}, on this computer or your local network, so rynx didn't connect \
             (if it's a name on your own network, add it to local_names in settings)",
            name,
            local.ip()
        )),
        None => Ok(()),
    }
}

/// Look `name` up and check its addresses
pub async fn resolve(name: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
    // Addresses written as such aren't names; their own checks apply
    if let Ok(ip) = name.trim_matches(['[', ']']).parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let addresses: Vec<SocketAddr> = match current().filter(|_| !is_local_name(name)) {
        // A name that doesn't exist, or no provider that can be reached (some networks block
        // encrypted DNS, and sign-in pages on public Wi-Fi need their own)
        Some(encrypted) => {
            lookup_encrypted(&encrypted, name).await?.into_iter().map(|ip| SocketAddr::new(ip, port)).collect()
        }
        None => {
            tokio::net::lookup_host((name, port)).await.map_err(|e| format!("Couldn't find {}: {}", name, e))?.collect()
        }
    };
    if addresses.is_empty() {
        return Err(format!("Couldn't find {}", name));
    }
    check(name, &addresses)?;
    Ok(addresses)
}

/// Connect to `name`, looked up and checked
pub async fn connect(name: &str, port: u16) -> Result<tokio::net::TcpStream, String> {
    let addresses = resolve(name, port).await?;
    tokio::net::TcpStream::connect(&addresses[..]).await.map_err(|e| e.to_string())
}

/// The resolver for the web clients
#[derive(Debug, Default)]
pub struct Resolver;

impl reqwest::dns::Resolve for Resolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let name = name.as_str().to_string();
        Box::pin(async move {
            let addresses =
                resolve(&name, 0).await.map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })?;
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn a_built_in_provider_falls_back_to_the_others_and_ones_own_doesnt() {
        assert_eq!(providers_for("quad9"), ["quad9", "cloudflare"]);
        assert_eq!(providers_for("cloudflare"), ["cloudflare", "quad9"]);
        assert_eq!(providers_for("https://dns.example/dns-query"), ["https://dns.example/dns-query"]);
        assert_eq!(provider_name("quad9"), "Quad9");
        assert_eq!(provider_name("https://dns.example/dns-query"), "dns.example");
    }

    #[test]
    fn the_provider_that_answered_is_kept_and_the_chosen_one_tried_again_later() {
        // Three, so "the rest in order" is seen: the built-in two and one of the test's own
        let providers = ["quad9", "cloudflare", "https://dns.example/dns-query"].map(String::from).to_vec();
        let encrypted = Encrypted::new("quad9", providers);
        let start = Instant::now();
        assert_eq!(encrypted.order(start), [0, 1, 2], "the chosen one first");
        encrypted.answered(0, start);
        assert!(take_notice().is_none(), "the chosen one answering says nothing");

        // Quad9 blocked: Cloudflare answered, and is asked first from then on, said once
        encrypted.answered(1, start);
        let notice = take_notice().unwrap();
        assert!(notice.starts_with("Quad9 can't be reached on this network"), "{notice}");
        assert!(notice.contains("through Cloudflare"), "{notice}");
        assert_eq!(encrypted.order(start + Duration::from_secs(60)), [1, 0, 2]);
        encrypted.answered(1, start + Duration::from_secs(60));
        assert!(take_notice().is_none());

        // After a while, the chosen one is asked first again
        let later = start + RETRY_CHOSEN;
        assert_eq!(encrypted.order(later), [0, 1, 2]);
        // Still blocked, Cloudflare answers again: kept, without saying so again
        encrypted.answered(1, later);
        assert!(take_notice().is_none());
        assert_eq!(encrypted.order(later + Duration::from_secs(1)), [1, 0, 2]);
        // Back on a network where it answers: the chosen one again
        encrypted.answered(0, later + RETRY_CHOSEN);
        assert_eq!(encrypted.order(later + RETRY_CHOSEN), [0, 1, 2]);
    }
}
