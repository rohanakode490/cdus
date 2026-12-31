use anyhow::Result;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use libp2p::PeerId;
use std::io::Read;
use std::time::Duration;

// -----------------------------------------------------------------------------
// Cryptographic Identifiers
// -----------------------------------------------------------------------------

/// Converts a hex-encoded Ed25519 public key into a libp2p PeerId string.
pub fn hex_to_peer_id(hex_pk: &str) -> Result<String> {
    let bytes = hex::decode(hex_pk)?;
    let pk = libp2p::identity::ed25519::PublicKey::try_from_bytes(&bytes)
        .map_err(|e| anyhow::anyhow!("Invalid ed25519 public key: {}", e))?;
    Ok(PeerId::from_public_key(&libp2p::identity::PublicKey::from(pk)).to_string())
}

// -----------------------------------------------------------------------------
// Web Metadata & URL Preview Extraction
// -----------------------------------------------------------------------------

/// A page's title and icon link sit near its start.
const MAX_PAGE_BYTES: u64 = 1 << 20;
/// Icons are stored and synced inside the clipboard item, so they must stay small.
const MAX_ICON_BYTES: u64 = 256 << 10;

fn decode_html_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}

fn extract_title(html: &str) -> Option<String> {
    // ASCII only: full lowercasing can change the length, and offsets must match `html`.
    let html_lower = html.to_ascii_lowercase();
    let start_idx = html_lower.find("<title")?;
    let tag_close = html_lower[start_idx..].find('>')? + start_idx + 1;
    let end_idx = html_lower[tag_close..].find("</title>")? + tag_close;
    let raw_title = &html[tag_close..end_idx];
    let decoded = decode_html_entities(raw_title.trim());
    if decoded.is_empty() {
        None
    } else {
        Some(decoded)
    }
}

fn extract_favicon_url(html: &str, page_url: &str) -> String {
    let parsed_page_url = match url::Url::parse(page_url) {
        Ok(u) => u,
        Err(_) => return String::new(),
    };

    let mut favicon_href = None;
    let html_lower = html.to_ascii_lowercase();
    for (idx, _) in html_lower.match_indices("<link") {
        if let Some(end_idx) = html_lower[idx..].find('>') {
            let tag = &html[idx..idx + end_idx];
            let tag_lower = tag.to_ascii_lowercase();
            if tag_lower.contains("rel=")
                && (tag_lower.contains("icon") || tag_lower.contains("shortcut"))
            {
                if let Some(href_start) = tag_lower.find("href=") {
                    let rest = &tag[href_start + 5..];
                    let href_val = match rest.chars().next() {
                        Some(quote @ ('"' | '\'')) => rest[1..].split(quote).next(),
                        _ => rest.split_whitespace().next(),
                    }
                    .unwrap_or("");
                    if !href_val.is_empty() {
                        favicon_href = Some(href_val.to_string());
                        break;
                    }
                }
            }
        }
    }

    let href = favicon_href.unwrap_or_else(|| "/favicon.ico".to_string());
    match parsed_page_url.join(&href) {
        Ok(resolved) => resolved.to_string(),
        Err(_) => format!("{}/favicon.ico", page_url),
    }
}

fn fetch_favicon_as_base64(url_str: &str) -> Option<String> {
    if url_str.is_empty() {
        return None;
    }
    let response = ureq::get(url_str)
        .timeout(Duration::from_secs(3))
        .call()
        .ok()?;

    let content_type = response.content_type().to_string();
    if !content_type.starts_with("image/") {
        return None;
    }
    let mut bytes = Vec::new();
    // One byte over the limit tells an oversized icon from one that just fits.
    let mut reader = response.into_reader().take(MAX_ICON_BYTES + 1);
    reader.read_to_end(&mut bytes).ok()?;

    if bytes.is_empty() || bytes.len() as u64 > MAX_ICON_BYTES {
        return None;
    }

    let b64 = BASE64_STANDARD.encode(&bytes);
    Some(format!("data:{};base64,{}", content_type, b64))
}

/// Resolves URL title and favicon for rich clipboard sync previews.
pub fn resolve_url_metadata(url_str: &str) -> Option<(String, String)> {
    let response = ureq::get(url_str)
        .timeout(Duration::from_secs(5))
        .call()
        .ok()?;

    let final_url = response.get_url().to_string();
    let mut page = Vec::new();
    let mut reader = response.into_reader().take(MAX_PAGE_BYTES);
    reader.read_to_end(&mut page).ok()?;
    let html = String::from_utf8_lossy(&page);

    let title = extract_title(&html).unwrap_or_else(|| {
        url::Url::parse(url_str)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_string()))
            .unwrap_or_else(|| "Link".to_string())
    });

    let favicon_url = extract_favicon_url(&html, &final_url);
    let favicon_base64 = fetch_favicon_as_base64(&favicon_url);

    Some((title, favicon_base64.unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::prelude::*;

    #[test]
    fn title_survives_letters_that_change_length_in_lowercase() {
        let html = "<p>İİİİİİ</p><TITLE lang=tr>İstanbul &amp; é</TITLE>";
        assert_eq!(extract_title(html).as_deref(), Some("İstanbul & é"));
        assert_eq!(extract_title("<title> </title>"), None);
        assert_eq!(extract_title("<title>cut off"), None);
    }

    #[test]
    fn favicon_url_is_found_or_defaults() {
        let icon = |html| extract_favicon_url(html, "https://a.example/dir/page");
        assert_eq!(
            icon("İİİİ<LINK REL='icon' title='İ' HREF='i.png'>é"),
            "https://a.example/dir/i.png"
        );
        assert_eq!(
            icon("<link rel=icon href=/i.png sizes=any>"),
            "https://a.example/i.png"
        );
        let default = "https://a.example/favicon.ico";
        assert_eq!(icon("<link rel=stylesheet href=a.css>"), default);
        assert_eq!(icon("<link rel=icon href=>"), default);
        assert_eq!(icon("<link rel=icon href='>"), default);
    }

    /// Serves `page` with an icon of the given type and size, and resolves it.
    fn resolve(page: &str, icon_type: &str, icon_len: usize) -> Option<(String, String)> {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.path("/page");
            then.status(200).body(page);
        });
        server.mock(|when, then| {
            when.path("/favicon.ico");
            then.status(200)
                .header("content-type", icon_type)
                .body("x".repeat(icon_len));
        });
        resolve_url_metadata(&server.url("/page"))
    }

    #[test]
    fn resolves_title_and_icon() {
        let (title, icon) = resolve("<title>Hi</title>", "image/png", 3).unwrap();
        assert_eq!(title, "Hi");
        assert_eq!(icon, "data:image/png;base64,eHh4");
    }

    #[test]
    fn rejects_icons_that_are_not_images_or_too_big() {
        for (kind, len) in [("text/html", 3), ("image/png", MAX_ICON_BYTES as usize + 1)] {
            let (title, icon) = resolve("<title>Hi</title>", kind, len).unwrap();
            assert_eq!((title.as_str(), icon.as_str()), ("Hi", ""), "{kind}");
        }
        let (_, icon) = resolve("", "image/png", MAX_ICON_BYTES as usize).unwrap();
        assert!(!icon.is_empty());
    }

    #[test]
    fn reads_only_the_start_of_a_huge_page() {
        let filler = "é".repeat(MAX_PAGE_BYTES as usize / 2);
        let (title, _) = resolve(&format!("<title>Hi</title>{filler}"), "image/png", 3).unwrap();
        assert_eq!(title, "Hi");
        let (title, _) = resolve(&format!("{filler}<title>Hi</title>"), "image/png", 3).unwrap();
        assert_eq!(title, "127.0.0.1");
    }
}
