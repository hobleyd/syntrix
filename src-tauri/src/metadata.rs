//! Comparing the photo metadata (EXIF, plus whether XMP differs) of one file's
//! two copies. Local copies are read from disk; copies on an `ssh://` root are
//! fetched with the same ssh that Unison uses.

use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;
use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::PathBuf;
use std::process::Stdio;

use crate::config::Profile;
use crate::unison::quiet_command;

/// Files larger than this aren't fetched (raw files can be huge).
const MAX_BYTES: u64 = 80 * 1024 * 1024;
/// Values longer than this (maker notes, embedded blobs) are summarised.
const MAX_VALUE_CHARS: usize = 160;

pub const IMAGE_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "jpe", "heic", "heif", "avif", "tif", "tiff", "png", "webp", "dng", "cr2",
    "nef", "nrw", "arw", "srw", "pef",
];

#[derive(Debug, PartialEq)]
enum Root {
    Local(PathBuf),
    /// `ssh://[user@]host[:port]/path`; `path` is absolute when the root was `ssh://host//abs`.
    Ssh {
        host: String,
        port: Option<String>,
        path: String,
    },
}

fn parse_root(root: &str) -> Result<Root> {
    let root = root.trim();
    if let Some(rest) = root.strip_prefix("ssh://") {
        let (hostpart, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i + 1..]),
            None => (rest, ""),
        };
        let (host, port) = match hostpart.rsplit_once(':') {
            Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
                (h.to_string(), Some(p.to_string()))
            }
            _ => (hostpart.to_string(), None),
        };
        if host.is_empty() {
            bail!("No host in {root}");
        }
        Ok(Root::Ssh {
            host,
            port,
            path: path.to_string(),
        })
    } else if root.contains("://") {
        bail!("Only local folders and ssh:// folders can be inspected")
    } else {
        Ok(Root::Local(PathBuf::from(root)))
    }
}

/// The value following `flag` in the profile's extra Unison arguments.
fn extra_arg(profile: &Profile, flag: &str) -> Option<String> {
    let args = shell_words::split(&profile.extra_args).ok()?;
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1).cloned())
}

fn read_copy(profile: &Profile, root: &str, rel: &str) -> Result<Vec<u8>> {
    match parse_root(root)? {
        Root::Local(dir) => {
            let path = dir.join(rel);
            let size = std::fs::metadata(&path)
                .with_context(|| format!("Can't read {}", path.display()))?
                .len();
            if size > MAX_BYTES {
                bail!("Too large to inspect ({} MB)", size / 1024 / 1024);
            }
            Ok(std::fs::read(&path)?)
        }
        Root::Ssh { host, port, path } => {
            let remote = if path.is_empty() {
                rel.to_string()
            } else {
                format!("{path}/{rel}")
            };
            let program = extra_arg(profile, "-sshcmd").unwrap_or_else(|| "ssh".into());
            let mut cmd = quiet_command(&program);
            cmd.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=15"]);
            if let Some(port) = port {
                cmd.args(["-p", &port]);
            }
            if let Some(extra) = extra_arg(profile, "-sshargs") {
                cmd.args(shell_words::split(&extra)?);
            }
            // Share Unison's connection to this host. ssh keeps the first value it
            // sees for an option, so the user's own -sshargs above still win.
            cmd.args(crate::ssh::mux_options());
            // The remote shell parses this, so quote the path for it.
            cmd.arg(&host).arg(format!(
                "head -c {MAX_BYTES} -- {}",
                shell_words::quote(&remote)
            ));
            let out = cmd
                .stdin(Stdio::null())
                .output()
                .with_context(|| format!("Couldn't run {program}"))?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                bail!(
                    "Couldn't fetch it from {host}: {}",
                    if err.is_empty() {
                        "ssh failed".into()
                    } else {
                        err
                    }
                );
            }
            Ok(out.stdout)
        }
    }
}

#[derive(Serialize, Default, Debug)]
pub struct SideInfo {
    /// Why this copy couldn't be fetched at all, if it couldn't.
    pub error: Option<String>,
    /// Why there's no EXIF to compare (e.g. "No EXIF data").
    pub exif_error: Option<String>,
    pub exif_tags: usize,
    pub xmp_fields: usize,
    pub bytes: u64,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct TagDiff {
    /// "EXIF" or "XMP".
    pub source: &'static str,
    pub tag: String,
    pub first: Option<String>,
    pub second: Option<String>,
}

#[derive(Serialize, Debug, Default)]
pub struct Comparison {
    pub first: SideInfo,
    pub second: SideInfo,
    /// Fields whose values differ, or that only one copy has. EXIF first, then XMP.
    pub differences: Vec<TagDiff>,
    pub same_exif: usize,
    pub same_xmp: usize,
    /// True when the files are byte-for-byte identical.
    pub identical: bool,
}

fn shorten(s: String) -> String {
    if s.chars().count() <= MAX_VALUE_CHARS {
        return s;
    }
    let cut: String = s.chars().take(MAX_VALUE_CHARS).collect();
    format!("{cut}…")
}

/// Tag name -> displayable value. Thumbnail-IFD tags are prefixed.
fn exif_tags(bytes: &[u8]) -> Result<BTreeMap<String, String>> {
    let exif = exif::Reader::new()
        .read_from_container(&mut Cursor::new(bytes))
        .map_err(|e| match e {
            exif::Error::NotFound(_) => anyhow!("No EXIF data"),
            exif::Error::InvalidFormat(_) | exif::Error::NotSupported(_) => {
                anyhow!("EXIF couldn't be read from this file type")
            }
            other => anyhow!("EXIF couldn't be read: {other}"),
        })?;
    let mut tags = BTreeMap::new();
    for f in exif.fields() {
        let name = if f.ifd_num == exif::In::THUMBNAIL {
            format!("Thumbnail {}", f.tag)
        } else {
            f.tag.to_string()
        };
        let value = match &f.value {
            exif::Value::Undefined(b, _) if b.len() > 64 => format!("{} bytes of data", b.len()),
            _ => f.display_value().with_unit(&exif).to_string(),
        };
        // Keep the full value for comparison; trim only for display later.
        tags.insert(name, value);
    }
    Ok(tags)
}

fn xmp_packet(bytes: &[u8]) -> Option<&[u8]> {
    let find = |needle: &[u8], from: usize| {
        bytes[from..]
            .windows(needle.len())
            .position(|w| w == needle)
            .map(|i| i + from)
    };
    let start = find(b"<x:xmpmeta", 0)?;
    let end = find(b"</x:xmpmeta>", start)? + b"</x:xmpmeta>".len();
    Some(&bytes[start..end])
}

/// Resolves the five XML entities and numeric character references.
fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest.find(';').filter(|&e| e <= 10) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// XMP property path -> value. Nested properties are joined with "/", list
/// items with ", ". e.g. "xmp:Rating" -> "4", "dc:subject" -> "beach, family".
fn xmp_fields(packet: &[u8]) -> BTreeMap<String, String> {
    use quick_xml::events::Event;
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut add = |key: String, value: String| {
        let value = value.trim().to_string();
        if key.is_empty() || value.is_empty() {
            return;
        }
        fields
            .entry(key)
            .and_modify(|v| {
                v.push_str(", ");
                v.push_str(&value);
            })
            .or_insert(value);
    };
    // Structural RDF/XMP elements don't name properties.
    let structural = |n: &str| n.starts_with("rdf:") || n.starts_with("x:") || n == "xmpmeta";
    let key_for = |stack: &[String], last: Option<&str>| {
        let mut parts: Vec<&str> = stack
            .iter()
            .map(String::as_str)
            .filter(|n| !structural(n))
            .collect();
        if let Some(l) = last {
            parts.push(l);
        }
        parts.join("/")
    };

    let mut reader = quick_xml::Reader::from_reader(packet);
    let mut stack: Vec<String> = vec![];
    let mut text = String::new();
    loop {
        match reader.read_event() {
            Ok(ev @ (Event::Start(_) | Event::Empty(_))) => {
                let (e, empty) = match &ev {
                    Event::Start(e) => (e, false),
                    Event::Empty(e) => (e, true),
                    _ => unreachable!(),
                };
                let qname = e.name();
                let name: String = {
                    let n: &str = qname.as_ref();
                    n.to_owned()
                };
                for attr in e.attributes().flatten() {
                    let k: String = {
                        let n: &str = attr.key.as_ref();
                        n.to_owned()
                    };
                    if k.starts_with("xmlns") || k.starts_with("xml:") || structural(&k) {
                        continue;
                    }
                    let raw: &str = attr.value.as_ref();
                    let v = unescape(raw);
                    let mut path = stack.clone();
                    if !structural(&name) {
                        path.push(name.clone());
                    }
                    add(key_for(&path, Some(&k)), v);
                }
                if !empty {
                    stack.push(name);
                    text.clear();
                }
            }
            Ok(Event::Text(t)) => text.push_str(&unescape(t.as_ref())),
            Ok(Event::CData(t)) => {
                let raw: &str = t.as_ref();
                text.push_str(raw);
            }
            Ok(Event::GeneralRef(r)) => {
                let entity: String = {
                    let n: &str = r.as_ref();
                    n.to_owned()
                };
                text.push_str(match entity.as_str() {
                    "amp" => "&",
                    "lt" => "<",
                    "gt" => ">",
                    "quot" => "\"",
                    "apos" => "'",
                    _ => "",
                });
            }
            Ok(Event::End(_)) => {
                let t = std::mem::take(&mut text);
                add(key_for(&stack, None), t);
                stack.pop();
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    fields
}

fn diff_maps(
    source: &'static str,
    a: &BTreeMap<String, String>,
    b: &BTreeMap<String, String>,
    out: &mut Vec<TagDiff>,
) -> usize {
    let mut same = 0;
    let names: std::collections::BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    for name in names {
        let (va, vb) = (a.get(name), b.get(name));
        if va == vb {
            same += 1;
        } else {
            out.push(TagDiff {
                source,
                tag: name.clone(),
                first: va.cloned().map(shorten),
                second: vb.cloned().map(shorten),
            });
        }
    }
    same
}

fn compare_bytes(a: Result<Vec<u8>>, b: Result<Vec<u8>>) -> Comparison {
    let mut cmp = Comparison::default();
    let mut exif = [BTreeMap::new(), BTreeMap::new()];
    let mut xmp = [BTreeMap::new(), BTreeMap::new()];
    let mut raw: [Option<Vec<u8>>; 2] = [None, None];

    for (i, (bytes, side)) in [(a, &mut cmp.first), (b, &mut cmp.second)]
        .into_iter()
        .enumerate()
    {
        match bytes {
            Err(e) => side.error = Some(e.to_string()),
            Ok(bytes) => {
                side.bytes = bytes.len() as u64;
                match exif_tags(&bytes) {
                    Ok(t) => exif[i] = t,
                    Err(e) => side.exif_error = Some(e.to_string()),
                }
                if let Some(packet) = xmp_packet(&bytes) {
                    xmp[i] = xmp_fields(packet);
                }
                side.exif_tags = exif[i].len();
                side.xmp_fields = xmp[i].len();
                raw[i] = Some(bytes);
            }
        }
    }
    cmp.identical = matches!((&raw[0], &raw[1]), (Some(x), Some(y)) if x == y);
    // Only compare when both copies were fetched; otherwise every field would "differ".
    if raw.iter().all(Option::is_some) {
        cmp.same_exif = diff_maps("EXIF", &exif[0], &exif[1], &mut cmp.differences);
        cmp.same_xmp = diff_maps("XMP", &xmp[0], &xmp[1], &mut cmp.differences);
    }
    cmp
}

/// Reads both copies of `rel` (concurrently) and compares their metadata.
pub fn compare(profile: &Profile, rel: &str) -> Comparison {
    let (p1, p2) = (profile.clone(), profile.clone());
    let (r1, r2) = (rel.to_string(), rel.to_string());
    let first = std::thread::spawn(move || read_copy(&p1, &p1.root1, &r1));
    let second = std::thread::spawn(move || read_copy(&p2, &p2.root2, &r2));
    let join = |h: std::thread::JoinHandle<Result<Vec<u8>>>| {
        h.join()
            .unwrap_or_else(|_| Err(anyhow!("Reading the file failed")))
    };
    compare_bytes(join(first), join(second))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal JPEG whose EXIF has the given ASCII tags (tag id, value).
    fn jpeg(tags: &[(u16, &str)]) -> Vec<u8> {
        let mut tiff = b"II*\0\x08\0\0\0".to_vec();
        let n = tags.len() as u16;
        let data_start = 8 + 2 + 12 * tags.len() + 4;
        let mut data = Vec::new();
        tiff.extend(n.to_le_bytes());
        for (id, value) in tags {
            let mut v = value.as_bytes().to_vec();
            v.push(0);
            tiff.extend(id.to_le_bytes());
            tiff.extend(2u16.to_le_bytes()); // ASCII
            tiff.extend((v.len() as u32).to_le_bytes());
            tiff.extend(((data_start + data.len()) as u32).to_le_bytes());
            data.extend(v);
        }
        tiff.extend(0u32.to_le_bytes());
        tiff.extend(data);
        let mut app1 = b"Exif\0\0".to_vec();
        app1.extend(tiff);
        let mut out = vec![0xFF, 0xD8, 0xFF, 0xE1];
        out.extend(((app1.len() + 2) as u16).to_be_bytes());
        out.extend(app1);
        out.extend([0xFF, 0xD9]);
        out
    }

    #[test]
    fn finds_changed_added_and_same_tags() {
        let a = jpeg(&[(0x010F, "Apple"), (0x0132, "2026:12:09 18:22:05")]);
        let b = jpeg(&[
            (0x010F, "Apple"),
            (0x0132, "2026:12:11 08:51:40"),
            (0x013B, "David"),
        ]);
        let c = compare_bytes(Ok(a), Ok(b));
        assert_eq!(c.first.error, None, "{c:?}");
        assert_eq!(c.same_exif, 1);
        assert!(!c.identical);
        assert_eq!(
            c.differences,
            vec![
                TagDiff {
                    source: "EXIF",
                    tag: "Artist".into(),
                    first: None,
                    second: Some("\"David\"".into())
                },
                TagDiff {
                    source: "EXIF",
                    tag: "DateTime".into(),
                    first: Some("2026-12-09 18:22:05".into()),
                    second: Some("2026-12-11 08:51:40".into()),
                },
            ]
        );
    }

    #[test]
    fn reports_unreadable_sides() {
        let c = compare_bytes(
            Ok(b"not an image".to_vec()),
            Err(anyhow!("Couldn't fetch it")),
        );
        assert!(c.first.exif_error.is_some());
        assert_eq!(c.second.error.as_deref(), Some("Couldn't fetch it"));
        assert!(c.differences.is_empty());
    }

    #[test]
    fn xmp_differences() {
        let packet = |rating: &str, keywords: &str| {
            format!(
                r#"..<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
                <rdf:Description rdf:about="" xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmlns:dc="http://purl.org/dc/elements/1.1/"
                  xmp:Rating="{rating}" xmp:CreatorTool="Lightroom">
                  <dc:subject><rdf:Bag>{keywords}</rdf:Bag></dc:subject>
                  <dc:title><rdf:Alt><rdf:li xml:lang="x-default">Fish &amp; chips</rdf:li></rdf:Alt></dc:title>
                </rdf:Description></rdf:RDF></x:xmpmeta>.."#
            )
            .into_bytes()
        };
        let a = packet("3", "<rdf:li>beach</rdf:li>");
        let b = packet("5", "<rdf:li>beach</rdf:li><rdf:li>family</rdf:li>");
        let fields = xmp_fields(xmp_packet(&a).unwrap());
        assert_eq!(
            fields.get("dc:title").map(String::as_str),
            Some("Fish & chips")
        );
        let c = compare_bytes(Ok(a), Ok(b));
        assert_eq!(c.same_xmp, 2, "{c:#?}");
        assert_eq!(
            c.differences,
            vec![
                TagDiff {
                    source: "XMP",
                    tag: "dc:subject".into(),
                    first: Some("beach".into()),
                    second: Some("beach, family".into())
                },
                TagDiff {
                    source: "XMP",
                    tag: "xmp:Rating".into(),
                    first: Some("3".into()),
                    second: Some("5".into())
                },
            ]
        );
    }

    #[test]
    fn roots() {
        assert_eq!(
            parse_root("/Users/me/Pictures").unwrap(),
            Root::Local("/Users/me/Pictures".into())
        );
        assert_eq!(
            parse_root("ssh://ishtar.example//home/me/Pictures").unwrap(),
            Root::Ssh {
                host: "ishtar.example".into(),
                port: None,
                path: "/home/me/Pictures".into()
            }
        );
        assert_eq!(
            parse_root("ssh://me@nas:2222/Pictures").unwrap(),
            Root::Ssh {
                host: "me@nas".into(),
                port: Some("2222".into()),
                path: "Pictures".into()
            }
        );
        assert!(parse_root("socket://nas:9000/x").is_err());
    }
}
