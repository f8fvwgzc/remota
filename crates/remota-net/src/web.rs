//! The viewer's files, built into the binary.

pub struct Asset {
    pub path: &'static str,
    pub body: &'static [u8],
}

macro_rules! embed {
    ($($path:literal),+ $(,)?) => {
        &[$(Asset {
            path: $path,
            body: include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../web/", $path)),
        }),+]
    };
}

pub static VIEWER: &[Asset] = embed![
    "api.js",
    "app.js",
    "clipboard-data.js",
    "codec.js",
    "display-mode.js",
    "display-switcher.js",
    "i18n.js",
    "i18n/de.json",
    "i18n/es.json",
    "i18n/fr.json",
    "i18n/ja.json",
    "i18n/ko.json",
    "i18n/pt.json",
    "i18n/zh-Hans.json",
    "i18n/zh-Hant.json",
    "icon-180.png",
    "icon.svg",
    "index.html",
    "input-sender.js",
    "input-soft-keyboard.js",
    "input-touch.js",
    "input.js",
    "mobile-ui.js",
    "overlay.js",
    "panel-stream.js",
    "panels.js",
    "presentation-watchdog.js",
    "session.js",
    "style.css",
    "transfer-clipboard.js",
    "transfer-queue.js",
    "transfer.js",
    "viewer.webmanifest",
    "zoom.js",
];

/// The file and MIME type behind a URL path, if it has the shape of a viewer resource.
pub fn resolve(path: &str) -> Option<(&str, &'static str)> {
    if path == "/" || path.starts_with("/display/") {
        return Some(("index.html", "text/html; charset=utf-8"));
    }
    let file = path.strip_prefix('/')?;
    if file
        .strip_prefix("i18n/")
        .is_some_and(|name| !name.contains('/') && name.ends_with(".json"))
    {
        return Some((file, "application/json"));
    }
    let (stem, extension) = file.rsplit_once('.')?;
    if stem.is_empty() || file.contains('/') {
        return None;
    }
    let mime = match extension {
        "js" => "text/javascript",
        "css" => "text/css",
        "svg" => "image/svg+xml",
        "webmanifest" => "application/manifest+json",
        "png" => "image/png",
        "webp" => "image/webp",
        _ => return None,
    };
    Some((file, mime))
}

/// Puts the status into the page, ahead of its first script, so the first paint needs no request.
pub fn inline_status(html: &[u8], status_json: &[u8]) -> Option<Vec<u8>> {
    let html = std::str::from_utf8(html).ok()?;
    let json = std::str::from_utf8(status_json).ok()?;
    let at = html.find("<script")?;
    let mut page = String::with_capacity(html.len() + json.len() + 48);
    page.push_str(&html[..at]);
    page.push_str("<script>window.__trInitialStatus=");
    for c in json.chars() {
        match c {
            // Nothing in the data may end the script or start a comment in it.
            '<' | '>' | '&' | '\u{2028}' | '\u{2029}' => {
                page.push_str(&format!("\\u{:04x}", u32::from(c)));
            }
            c => page.push(c),
        }
    }
    page.push_str(";</script>");
    page.push_str(&html[at..]);
    Some(page.into_bytes())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::{fs, io};

    use serde_json::Value;
    use sha2::{Digest, Sha256};

    use super::*;

    fn walk(dir: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_dir() {
                walk(&path, files)?;
            } else {
                files.push(path);
            }
        }
        Ok(())
    }

    #[test]
    fn every_viewer_file_is_embedded_and_can_be_served() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web");
        let mut files = Vec::new();
        walk(&root, &mut files).unwrap();
        let mut on_disk: Vec<_> = files
            .iter()
            .map(|file| file.strip_prefix(&root).unwrap().to_str().unwrap())
            .filter(|file| !file.ends_with(".DS_Store"))
            .collect();
        on_disk.sort_unstable();
        let mut embedded: Vec<_> = VIEWER.iter().map(|asset| asset.path).collect();
        embedded.sort_unstable();
        assert_eq!(embedded, on_disk);
        for file in embedded.iter().filter(|file| **file != "index.html") {
            assert_eq!(
                resolve(&format!("/{file}")).map(|(name, _)| name),
                Some(*file)
            );
        }
    }

    /// Browsers keep a translation until this number changes.
    #[test]
    fn i18n_version_matches_the_translations() {
        let text = |path: &str| {
            let asset = VIEWER.iter().find(|asset| asset.path == path).unwrap();
            std::str::from_utf8(asset.body).unwrap()
        };
        let mut hash = Sha256::new();
        for lang in ["zh-Hans", "zh-Hant", "ja", "ko", "de", "fr", "es", "pt"] {
            let pack: Value = serde_json::from_str(text(&format!("i18n/{lang}.json"))).unwrap();
            hash.update(format!("{lang}\0{pack}\0"));
        }
        let version: String = hash.finalize()[..6]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let expected = format!("export const I18N_VERSION = '{version}';");
        assert_eq!(text("i18n.js").lines().next(), Some(expected.as_str()));
    }

    #[test]
    fn only_flat_files_and_translations_resolve() {
        assert_eq!(
            resolve("/display/1"),
            Some(("index.html", "text/html; charset=utf-8"))
        );
        assert_eq!(
            resolve("/i18n/de.json"),
            Some(("i18n/de.json", "application/json"))
        );
        for path in [
            "",
            "/index.html",
            "/.js",
            "/js",
            "/sub/file.js",
            "/../Info.plist",
            "/i18n/../app.js",
            "/i18n/../secret.json",
            "/i18n/sub/de.json",
            "/de.json",
        ] {
            let served = resolve(path).filter(|(file, _)| VIEWER.iter().any(|a| a.path == *file));
            assert_eq!(served, None, "{path}");
        }
    }

    #[test]
    fn inlined_status_cannot_break_out_of_the_script() {
        let page = inline_status(
            b"<head><script src=x></script>",
            "{\"a\":\"</script>&\u{2028}\u{2029}\"}".as_bytes(),
        );
        assert_eq!(
            String::from_utf8(page.unwrap()).unwrap(),
            "<head><script>window.__trInitialStatus={\"a\":\"\\u003c/script\\u003e\\u0026\\u2028\\u2029\"};</script><script src=x></script>"
        );
        assert!(inline_status(b"<p>no script</p>", b"{}").is_none());
    }
}
