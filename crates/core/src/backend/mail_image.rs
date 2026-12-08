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
            let document = dom_query::Document::from(html.as_ref());
            for image in document.select("img").nodes() {
                urls.extend(image.attr("src").and_then(|value| parse_source_url(&value)));
                let srcset = image.attr("srcset").and_then(|value| {
                    value
                        .trim()
                        .split(|ch: char| ch == ',' || ch.is_whitespace())
                        .next()
                        .and_then(parse_source_url)
                });
                urls.extend(srcset);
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

    /// При постоянном разрешении домен From должен подписать заголовки,
    /// определяющие отправителя и формат письма, а также всё тело.
    pub async fn sender_verified(&self) -> bool {
        use mail_auth::{AuthenticatedMessage, DkimResult, MessageAuthenticator};
        let Some(mut message) = AuthenticatedMessage::parse(&self.raw) else {
            return false;
        };
        let Some((_, domain)) = self.sender.rsplit_once('@') else {
            return false;
        };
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
        {
            return false;
        }
        let mime_headers = [
            "mime-version",
            "content-type",
            "content-transfer-encoding",
            "content-disposition",
        ];
        let mut present_headers = HashSet::new();
        for (name, _) in message.headers() {
            if let Some(header) = mime_headers
                .iter()
                .find(|header| name.eq_ignore_ascii_case(header.as_bytes()))
                && !present_headers.insert(*header)
            {
                return false;
            }
        }
        message.retain_dkim_signatures(|signature| {
            if signature_covers_sender(signature, &self.sender, domain)
                && present_headers.iter().all(|header| {
                    signature
                        .h
                        .iter()
                        .any(|name| name.eq_ignore_ascii_case(header))
                })
            {
                Ok(())
            } else {
                Err(mail_auth::dkim::DkimError::AuidMismatch)
            }
        });
        if message.dkim_signatures().is_empty() {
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
                    signature_covers_sender(signature, &self.sender, domain)
                })
        })
    }
}

fn signature_covers_sender(
    signature: &mail_auth::dkim::Signature,
    sender: &str,
    domain: &str,
) -> bool {
    let domain_identity = signature
        .i
        .strip_prefix('@')
        .is_some_and(|identity| identity.eq_ignore_ascii_case(domain));
    signature.l == 0
        && signature.atps.is_none()
        && signature.d.eq_ignore_ascii_case(domain)
        && (signature.i.is_empty() || domain_identity || signature.i.eq_ignore_ascii_case(sender))
        && signature
            .h
            .iter()
            .any(|name| name.eq_ignore_ascii_case("from"))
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

pub(super) fn public_address(address: IpAddr) -> bool {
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

#[cfg(test)]
#[test]
fn image_sender_signature_may_use_a_domain_identity() {
    use mail_auth::dkim::Signature;
    for (tag, expected) in [
        ("", true),
        ("i=@example.test; ", true),
        ("i=third@example.test; ", false),
    ] {
        let value =
            format!("v=1; a=rsa-sha256; d=example.test; s=test; h=From; {tag}bh=YWJj; b=YWJj");
        let signature = Signature::parse(value.as_bytes()).unwrap();
        assert_eq!(
            signature_covers_sender(&signature, "owner@example.test", "example.test"),
            expected
        );
    }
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
