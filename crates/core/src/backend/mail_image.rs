use crate::{Error, Result};
use std::{collections::HashSet, net::IpAddr, time::Duration};
use url::Url;

pub struct MailImageSource {
    raw: Vec<u8>,
    sender: String,
    urls: HashSet<Url>,
}

impl MailImageSource {
    pub(crate) fn parse(raw: Vec<u8>) -> Result<Self> {
        let mime = mail_parser::MessageParser::default()
            .parse(&raw)
            .ok_or_else(|| Error::Other("Не удалось прочитать письмо".into()))?;
        let sender = mime
            .from()
            .and_then(|value| value.first())
            .and_then(|address| address.address())
            .unwrap_or_default()
            .to_owned();
        let mut urls = HashSet::new();
        if let Some(html) = mime.body_html(0) {
            let document = scraper::Html::parse_fragment(&html);
            let selector = scraper::Selector::parse("img").expect("постоянный селектор");
            for image in document.select(&selector) {
                urls.extend(image.value().attr("src").and_then(parse_source_url));
                let srcset = image.value().attr("srcset").and_then(|value| {
                    value
                        .trim()
                        .split(|ch: char| ch == ',' || ch.is_whitespace())
                        .next()
                });
                urls.extend(srcset.and_then(parse_source_url));
            }
        }
        Ok(Self { raw, sender, urls })
    }

    pub fn sender(&self) -> &str {
        &self.sender
    }

    pub fn contains_url(&self, value: &str) -> bool {
        parse_source_url(value).is_some_and(|url| self.urls.contains(&url))
    }

    /// При постоянном разрешении DKIM должен подтвердить адрес целиком и
    /// подписать From и всё тело. Заголовки Authentication-Results этого не доказывают.
    pub async fn sender_verified(&self) -> bool {
        use mail_auth::{AuthenticatedMessage, DkimResult, MessageAuthenticator};
        let Some(message) = AuthenticatedMessage::parse(&self.raw) else {
            return false;
        };
        let Some((_, domain)) = self.sender.rsplit_once('@') else {
            return false;
        };
        let mut signatures = message
            .headers()
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(b"dkim-signature"))
            .peekable();
        if message.from_addresses().len() != 1
            || !message
                .first_from_address()
                .eq_ignore_ascii_case(&self.sender)
            || message
                .headers()
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case(b"from"))
                .count()
                != 1
            || signatures.peek().is_none()
            || !signatures.all(|(_, value)| {
                mail_auth::dkim::Signature::parse(value).is_ok_and(|signature| {
                    signature.d.eq_ignore_ascii_case(domain) && signature.atps.is_none()
                })
            })
        {
            return false;
        }
        let Ok(authenticator) = MessageAuthenticator::new_system_conf() else {
            return false;
        };
        let Ok(results) =
            tokio::time::timeout(Duration::from_secs(5), authenticator.verify_dkim(&message)).await
        else {
            return false;
        };
        results.iter().any(|output| {
            output.result() == &DkimResult::Pass
                && output.signature().is_some_and(|signature| {
                    signature.l == 0
                        && signature.d.eq_ignore_ascii_case(domain)
                        && signature.i.eq_ignore_ascii_case(&self.sender)
                        && signature
                            .h
                            .iter()
                            .any(|name| name.eq_ignore_ascii_case("from"))
                })
        })
    }
}

fn parse_source_url(value: &str) -> Option<Url> {
    let value = value.trim().replace(['\t', '\r', '\n'], "");
    let value = if value.starts_with("//") {
        format!("https:{value}")
    } else {
        value
    };
    let url = Url::parse(&value).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

fn public_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !ip.is_private()
                && !ip.is_link_local()
                && !ip.is_loopback()
                && !(a == 0
                    || a >= 224
                    || (a == 100 && (64..=127).contains(&b))
                    || (a == 198 && (b == 18 || b == 19))
                    || matches!(
                        (a, b, c),
                        (192, 0, 0 | 2) | (192, 88, 99) | (198, 51, 100) | (203, 0, 113)
                    ))
        }
        IpAddr::V6(ip) => {
            if let Some(mapped) = ip.to_ipv4_mapped() {
                return public_address(IpAddr::V4(mapped));
            }
            let [first, second, ..] = ip.segments();
            first & 0xe000 == 0x2000
                && first != 0x2002
                && !(first == 0x2001 && (second < 0x0200 || second == 0x0db8))
                && !(first == 0x3fff && second < 0x1000)
        }
    }
}

#[cfg(test)]
#[test]
fn image_loading_rejects_ipv6_transition_and_nonpublic_ranges() {
    for address in [
        "2002::1",
        "2001::1",
        "::ffff:192.0.0.3",
        "192.0.2.1",
        "198.51.100.1",
        "203.0.113.1",
        "3fff::1",
        "fd00::1",
        "::1",
    ] {
        assert!(!public_address(address.parse().unwrap()));
    }
    assert!(public_address("2606:4700::1111".parse().unwrap()));
}

#[cfg(test)]
#[tokio::test]
async fn image_scope_uses_the_mime_and_does_not_trust_a_sender_header() {
    let raw = concat!(
        "From: owner@example.test\r\n",
        "Authentication-Results: mx.example.test; dkim=pass; dmarc=pass\r\n",
        "Content-Type: text/html; charset=utf-8\r\n\r\n",
        "<img src=\"https://images.example.test/photo?a=1&amp;b=2\">",
        "<a href=\"https://images.example.test/text-only\">Ссылка</a>",
    );
    let message = MailImageSource::parse(raw.as_bytes().to_vec()).unwrap();
    assert_eq!(message.sender(), "owner@example.test");
    assert!(message.contains_url("https://images.example.test/photo?a=1&b=2"));
    assert!(!message.contains_url("https://images.example.test/text-only"));
    assert!(!message.contains_url("https://images.example.test/other-message"));
    assert!(!message.sender_verified().await);
}

pub async fn fetch_remote_mail_image(value: &str) -> Result<(String, Vec<u8>)> {
    let invalid = || Error::AccountConfig("Недопустимый адрес внешнего изображения".into());
    let url = parse_source_url(value).ok_or_else(invalid)?;
    if !matches!(
        (url.scheme(), url.port_or_known_default()),
        ("http", Some(80)) | ("https", Some(443))
    ) {
        return Err(invalid());
    }
    let host = url.host_str().ok_or_else(invalid)?;
    let lookup = (
        host.trim_matches(['[', ']']),
        url.port_or_known_default().ok_or_else(invalid)?,
    );
    let addresses = tokio::time::timeout(Duration::from_secs(8), tokio::net::lookup_host(lookup))
        .await
        .map_err(|_| invalid())??
        .collect::<Vec<_>>();
    if addresses.is_empty()
        || addresses
            .iter()
            .any(|address| !public_address(address.ip()))
    {
        return Err(invalid());
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(host, &addresses)
        .timeout(Duration::from_secs(12))
        .build()
        .map_err(|_| invalid())?;
    let mut response = client.get(url).send().await.map_err(|_| invalid())?;
    const MAX_BYTES: u64 = 5 * 1024 * 1024;
    let mime = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .filter(|mime| {
            matches!(
                *mime,
                "image/png"
                    | "image/jpeg"
                    | "image/gif"
                    | "image/webp"
                    | "image/avif"
                    | "image/bmp"
            )
        })
        .ok_or_else(invalid)?
        .to_owned();
    if !response.status().is_success()
        || response
            .content_length()
            .is_some_and(|size| size > MAX_BYTES)
    {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| invalid())? {
        if (bytes.len() + chunk.len()) as u64 > MAX_BYTES {
            return Err(invalid());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((mime, bytes))
}
