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

fn remote_path(root_path: &str, rel: &str) -> String {
    if root_path.is_empty() {
        rel.to_string()
    } else {
        format!("{root_path}/{rel}")
    }
}

/// An ssh command to `host`, set up like Unison's, ready for the remote command.
fn ssh_command(
    profile: &Profile,
    host: &str,
    port: Option<&str>,
) -> Result<(String, std::process::Command)> {
    let program = extra_arg(profile, "-sshcmd").unwrap_or_else(|| "ssh".into());
    let mut cmd = quiet_command(&program);
    cmd.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=15"]);
    if let Some(port) = port {
        cmd.args(["-p", port]);
    }
    if let Some(extra) = extra_arg(profile, "-sshargs") {
        cmd.args(shell_words::split(&extra)?);
    }
    // Share Unison's connection to this host. ssh keeps the first value it
    // sees for an option, so the user's own -sshargs above still win.
    cmd.args(crate::ssh::mux_options());
    cmd.arg(host);
    Ok((program, cmd))
}

/// Replaces one copy of `rel` with `bytes`, keeping its permissions. The new
/// contents go to a temporary file next to it first, then replace it in one step.
fn write_copy(profile: &Profile, root: &str, rel: &str, bytes: &[u8]) -> Result<()> {
    match parse_root(root)? {
        Root::Local(dir) => {
            let path = dir.join(rel);
            let perms = std::fs::metadata(&path)
                .with_context(|| format!("Can't read {}", path.display()))?
                .permissions();
            let mut tmp = path.clone().into_os_string();
            tmp.push(".syntrix-tmp");
            let tmp = PathBuf::from(tmp);
            std::fs::write(&tmp, bytes).with_context(|| format!("Can't write {}", tmp.display()))?;
            std::fs::set_permissions(&tmp, perms)?;
            std::fs::rename(&tmp, &path).inspect_err(|_| {
                let _ = std::fs::remove_file(&tmp);
            })?;
            Ok(())
        }
        Root::Ssh { host, port, path } => {
            use std::io::Write;
            let remote = shell_words::quote(&remote_path(&path, rel)).into_owned();
            let tmp = shell_words::quote(&format!("{}.syntrix-tmp", remote_path(&path, rel))).into_owned();
            let (program, mut cmd) = ssh_command(profile, &host, port.as_deref())?;
            // cp -p first so the temporary file has the original's permissions.
            cmd.arg(format!(
                "cp -p -- {remote} {tmp} && cat > {tmp} && mv -f -- {tmp} {remote} || {{ rm -f -- {tmp}; exit 1; }}"
            ));
            let mut child = cmd
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .with_context(|| format!("Couldn't run {program}"))?;
            child.stdin.take().unwrap().write_all(bytes)?;
            let out = child.wait_with_output()?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                bail!(
                    "Couldn't write it on {host}: {}",
                    if err.is_empty() { "ssh failed".into() } else { err }
                );
            }
            Ok(())
        }
    }
}

/// Sets the keywords of one copy of a JPEG: the copy at `root` is rewritten in
/// place with only its XMP `dc:subject` (and IPTC Keywords, if it has them) changed.
pub fn set_copy_keywords(profile: &Profile, root: &str, rel: &str, keywords: &[String]) -> Result<()> {
    let bytes = read_copy(profile, root, rel)?;
    let updated = set_keywords(&bytes, keywords)?;
    if jpeg_image_data(&updated) != jpeg_image_data(&bytes) {
        bail!("Rewriting the keywords would have changed the image; nothing was written");
    }
    write_copy(profile, root, rel, &updated)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn find_from(hay: &str, needle: &str, from: usize) -> Option<usize> {
    hay.get(from..)?.find(needle).map(|i| i + from)
}

/// The XMP packet with its `dc:subject` bag replaced by `keywords` (added if missing).
fn xmp_with_keywords(packet: &str, keywords: &[String]) -> Result<String> {
    let items: String = keywords
        .iter()
        .map(|k| format!("<rdf:li>{}</rdf:li>", xml_escape(k)))
        .collect();
    let subject = if keywords.is_empty() {
        "<dc:subject><rdf:Bag/></dc:subject>".to_string()
    } else {
        format!("<dc:subject><rdf:Bag>{items}</rdf:Bag></dc:subject>")
    };
    if let Some(start) = packet.find("<dc:subject") {
        let open_end = find_from(packet, ">", start).ok_or_else(|| anyhow!("Broken XMP"))?;
        let end = if packet[..open_end].ends_with('/') {
            open_end + 1
        } else {
            find_from(packet, "</dc:subject>", open_end).ok_or_else(|| anyhow!("Broken XMP"))?
                + "</dc:subject>".len()
        };
        return Ok(format!("{}{subject}{}", &packet[..start], &packet[end..]));
    }
    // No dc:subject yet: add it to the first rdf:Description.
    let start = packet
        .find("<rdf:Description")
        .ok_or_else(|| anyhow!("The XMP has no rdf:Description to add keywords to"))?;
    let open_end = find_from(packet, ">", start).ok_or_else(|| anyhow!("Broken XMP"))?;
    let self_closing = packet[..open_end].ends_with('/');
    let mut tag = packet[start..if self_closing { open_end - 1 } else { open_end }].to_string();
    if !packet.contains("xmlns:dc=") {
        tag.push_str(" xmlns:dc=\"http://purl.org/dc/elements/1.1/\"");
    }
    let rest = &packet[open_end + 1..];
    Ok(if self_closing {
        format!("{}{tag}>{subject}</rdf:Description>{rest}", &packet[..start])
    } else {
        format!("{}{tag}>{subject}{rest}", &packet[..start])
    })
}

const XMP_HEADER: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";

fn segment_bytes(marker: u8, payload: &[u8]) -> Result<Vec<u8>> {
    if payload.len() + 2 > u16::MAX as usize {
        bail!("The metadata is too large for a JPEG segment");
    }
    let mut v = vec![0xFF, marker];
    v.extend(((payload.len() + 2) as u16).to_be_bytes());
    v.extend_from_slice(payload);
    Ok(v)
}

/// An APP13 payload with its IPTC Keywords replaced. Other IPTC data and
/// Photoshop resources are kept as they are.
fn iptc_with_keywords(payload: &[u8], keywords: &[String]) -> Option<Vec<u8>> {
    let body = payload.strip_prefix(b"Photoshop 3.0\0")?;
    let mut out = b"Photoshop 3.0\0".to_vec();
    let mut i = 0;
    let mut changed = false;
    while i + 12 <= body.len() && &body[i..i + 4] == b"8BIM" {
        let id = u16::from_be_bytes([body[i + 4], body[i + 5]]);
        let name_len = body[i + 6] as usize;
        let name_total = (1 + name_len + 1) & !1; // padded to even
        let size_at = i + 6 + name_total;
        let size = u32::from_be_bytes(body.get(size_at..size_at + 4)?.try_into().ok()?) as usize;
        let data_at = size_at + 4;
        let data = body.get(data_at..data_at + size)?;
        let next = data_at + size + (size & 1);
        if id == 0x0404 {
            let mut iim = vec![];
            let mut j = 0;
            while j + 5 <= data.len() && data[j] == 0x1C {
                let len = u16::from_be_bytes([data[j + 3], data[j + 4]]) as usize;
                if len & 0x8000 != 0 || j + 5 + len > data.len() {
                    return None;
                }
                if !(data[j + 1] == 2 && data[j + 2] == 25) {
                    iim.extend_from_slice(&data[j..j + 5 + len]);
                }
                j += 5 + len;
            }
            for k in keywords {
                let k = k.as_bytes();
                iim.extend([0x1C, 2, 25]);
                iim.extend((k.len().min(64) as u16).to_be_bytes());
                iim.extend_from_slice(&k[..k.len().min(64)]);
            }
            out.extend_from_slice(&body[i..size_at]);
            out.extend((iim.len() as u32).to_be_bytes());
            out.extend(&iim);
            if iim.len() & 1 == 1 {
                out.push(0);
            }
            changed = true;
        } else {
            out.extend_from_slice(body.get(i..next.min(body.len()))?);
        }
        i = next;
    }
    out.extend_from_slice(body.get(i..)?);
    changed.then_some(out)
}

/// The JPEG with its keywords set to `keywords`. Only the XMP packet's
/// `dc:subject` and existing IPTC Keywords change; everything else is copied as is.
fn set_keywords(bytes: &[u8], keywords: &[String]) -> Result<Vec<u8>> {
    let segments = jpeg_segments(bytes).ok_or_else(|| anyhow!("Only JPEG keywords can be changed"))?;
    let mut out = vec![0xFF, 0xD8];
    let mut wrote_xmp = false;
    let has_xmp = segments
        .iter()
        .any(|(m, p)| *m == 0xE1 && p.starts_with(XMP_HEADER));
    for (marker, payload) in &segments {
        let (marker, payload) = (*marker, *payload);
        // With no XMP yet, add it after the APPn segments, before the image tables.
        if !has_xmp && !wrote_xmp && !(0xE0..=0xEF).contains(&marker) {
            let packet = "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?><x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"><rdf:Description rdf:about=\"\"/></rdf:RDF></x:xmpmeta><?xpacket end=\"w\"?>";
            let mut p = XMP_HEADER.to_vec();
            p.extend(xmp_with_keywords(packet, keywords)?.into_bytes());
            out.extend(segment_bytes(0xE1, &p)?);
            wrote_xmp = true;
        }
        if marker == 0xDA {
            // The SOS entry already holds its length bytes (see jpeg_segments).
            out.extend([0xFF, 0xDA]);
            out.extend_from_slice(payload);
            return Ok(out);
        }
        if marker == 0xE1 && payload.starts_with(XMP_HEADER) && !wrote_xmp {
            let packet = std::str::from_utf8(&payload[XMP_HEADER.len()..])
                .context("The XMP isn't valid UTF-8")?;
            let mut p = XMP_HEADER.to_vec();
            p.extend(xmp_with_keywords(packet, keywords)?.into_bytes());
            out.extend(segment_bytes(0xE1, &p)?);
            wrote_xmp = true;
            continue;
        }
        if marker == 0xED {
            if let Some(p) = iptc_with_keywords(payload, keywords) {
                out.extend(segment_bytes(0xED, &p)?);
                continue;
            }
        }
        out.extend(segment_bytes(marker, payload)?);
    }
    bail!("The JPEG has no image data")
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
            let remote = remote_path(&path, rel);
            let (program, mut cmd) = ssh_command(profile, &host, port.as_deref())?;
            // The remote shell parses this, so quote the path for it.
            cmd.arg(format!(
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
    /// Keywords from XMP `dc:subject` and IPTC Keywords, de-duplicated, in order.
    pub keywords: Vec<String>,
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
    /// For JPEGs: whether the image itself is the same once the metadata segments
    /// (EXIF/XMP in APP1, IPTC in APP13, comments) are set aside. None otherwise.
    pub same_image: Option<bool>,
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

/// The segments of a JPEG up to and including the image data, as
/// (marker, payload). The last entry is SOS: its length bytes, header and
/// everything after it, so writing it back after FF DA restores it exactly.
/// None if this isn't a JPEG or the segment structure is broken.
fn jpeg_segments(bytes: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    if !bytes.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut out = vec![];
    let mut i = 2;
    loop {
        // Markers may be padded with any number of 0xFF fill bytes.
        if *bytes.get(i)? != 0xFF {
            return None;
        }
        while *bytes.get(i + 1)? == 0xFF {
            i += 1;
        }
        let marker = bytes[i + 1];
        match marker {
            0xD8 | 0x01 | 0xD0..=0xD7 => {
                i += 2;
                continue;
            }
            0xD9 => return Some(out),
            _ => {}
        }
        let len = u16::from_be_bytes([*bytes.get(i + 2)?, *bytes.get(i + 3)?]) as usize;
        if len < 2 || i + 2 + len > bytes.len() {
            return None;
        }
        if marker == 0xDA {
            out.push((marker, &bytes[i + 2..]));
            return Some(out);
        }
        out.push((marker, &bytes[i + 4..i + 2 + len]));
        i += 2 + len;
    }
}

/// Metadata-only JPEG segments: APP1 (EXIF, XMP), APP13 (IPTC) and comments.
fn is_metadata_segment(marker: u8) -> bool {
    matches!(marker, 0xE1 | 0xED | 0xFE)
}

/// Everything in a JPEG except its metadata segments.
fn jpeg_image_data(bytes: &[u8]) -> Option<Vec<u8>> {
    let segments = jpeg_segments(bytes)?;
    let mut out = vec![];
    for (marker, payload) in segments {
        if !is_metadata_segment(marker) {
            out.push(marker);
            out.extend_from_slice(payload);
        }
    }
    Some(out)
}

/// IPTC Keywords (record 2, dataset 25) from a JPEG's APP13 segments.
fn iptc_keywords(bytes: &[u8]) -> Vec<String> {
    let mut out = vec![];
    for (_, payload) in jpeg_segments(bytes).unwrap_or_default() {
        if !payload.starts_with(b"Photoshop 3.0\0") {
            continue;
        }
        let mut i = 0;
        while i + 5 <= payload.len() {
            if payload[i] == 0x1C && payload[i + 1] == 2 && payload[i + 2] == 25 {
                let len = u16::from_be_bytes([payload[i + 3], payload[i + 4]]) as usize;
                let start = i + 5;
                if len & 0x8000 != 0 || start + len > payload.len() {
                    break;
                }
                let k = String::from_utf8_lossy(&payload[start..start + len])
                    .trim()
                    .to_string();
                if !k.is_empty() {
                    out.push(k);
                }
                i = start + len;
            } else {
                i += 1;
            }
        }
    }
    out
}

/// The items of the XMP `dc:subject` bag.
fn xmp_keywords(packet: &[u8]) -> Vec<String> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_reader(packet);
    let (mut in_subject, mut in_li) = (false, false);
    let mut text = String::new();
    let mut out = vec![];
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match {
                let q = e.name();
                let n: &str = q.as_ref();
                n.to_owned()
            }
            .as_str()
            {
                "dc:subject" => in_subject = true,
                "rdf:li" if in_subject => {
                    in_li = true;
                    text.clear();
                }
                _ => {}
            },
            Ok(Event::Text(t)) if in_li => {
                let raw: &str = t.as_ref();
                text.push_str(&unescape(raw))
            }
            Ok(Event::GeneralRef(r)) if in_li => {
                let raw: &str = r.as_ref();
                text.push_str(&unescape(&format!("&{raw};")))
            }
            Ok(Event::End(e)) => match {
                let q = e.name();
                let n: &str = q.as_ref();
                n.to_owned()
            }
            .as_str()
            {
                "dc:subject" => in_subject = false,
                "rdf:li" if in_li => {
                    in_li = false;
                    let k = text.trim();
                    if !k.is_empty() {
                        out.push(k.to_string());
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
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
                let mut keywords = vec![];
                if let Some(packet) = xmp_packet(&bytes) {
                    xmp[i] = xmp_fields(packet);
                    keywords = xmp_keywords(packet);
                }
                for k in iptc_keywords(&bytes) {
                    if !keywords.contains(&k) {
                        keywords.push(k);
                    }
                }
                side.keywords = keywords;
                side.exif_tags = exif[i].len();
                side.xmp_fields = xmp[i].len();
                raw[i] = Some(bytes);
            }
        }
    }
    cmp.identical = matches!((&raw[0], &raw[1]), (Some(x), Some(y)) if x == y);
    // Only compare when both copies were fetched; otherwise every field would "differ".
    if let (Some(x), Some(y)) = (&raw[0], &raw[1]) {
        if let (Some(ix), Some(iy)) = (jpeg_image_data(x), jpeg_image_data(y)) {
            cmp.same_image = Some(ix == iy);
        }
    }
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

    /// A JPEG with an XMP segment holding `keywords`, optional IPTC keywords, and `scan` as image data.
    fn tagged_jpeg(keywords: &[&str], iptc: &[&str], scan: &[u8]) -> Vec<u8> {
        let seg = |marker: u8, payload: &[u8]| {
            let mut v = vec![0xFF, marker];
            v.extend(((payload.len() + 2) as u16).to_be_bytes());
            v.extend_from_slice(payload);
            v
        };
        let items: String = keywords
            .iter()
            .map(|k| format!("<rdf:li>{k}</rdf:li>"))
            .collect();
        let xmp = format!(
            r#"http://ns.adobe.com/xap/1.0/\0<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:subject><rdf:Bag>{items}</rdf:Bag></dc:subject></rdf:Description></rdf:RDF></x:xmpmeta>"#
        );
        let mut out = vec![0xFF, 0xD8];
        out.extend(seg(0xE0, b"JFIF\0\x01\x01"));
        out.extend(seg(0xE1, xmp.as_bytes()));
        out.extend(seg(0xDB, b"quant tables"));
        if !iptc.is_empty() {
            let mut iim = vec![0x1C, 2, 0, 0, 2, 0, 4]; // record version
            for k in iptc {
                iim.extend([0x1C, 2, 25]);
                iim.extend((k.len() as u16).to_be_bytes());
                iim.extend(k.as_bytes());
            }
            let mut p = b"Photoshop 3.0\08BIM\x04\x04\0\0".to_vec();
            p.extend((iim.len() as u32).to_be_bytes());
            p.extend(&iim);
            if iim.len() % 2 == 1 {
                p.push(0);
            }
            out.extend(seg(0xED, &p));
        }
        out.extend(seg(0xDA, b"\x03\x01\0\x02\x11"));
        out.extend_from_slice(scan);
        out.extend([0xFF, 0xD9]);
        out
    }

    #[test]
    fn added_keywords_with_the_same_image() {
        let tagged = tagged_jpeg(&["Disey", "beach &amp; sun"], &["Disey"], b"pixels");
        let plain = tagged_jpeg(&[], &[], b"pixels");
        let c = compare_bytes(Ok(tagged), Ok(plain));
        assert_eq!(c.first.keywords, vec!["Disey", "beach & sun"]);
        assert!(c.second.keywords.is_empty());
        assert_eq!(c.same_image, Some(true));
        assert!(!c.identical);
    }

    #[test]
    fn different_image_data() {
        let a = tagged_jpeg(&["x"], &[], b"pixels");
        let b = tagged_jpeg(&["x"], &[], b"pixelz");
        assert_eq!(compare_bytes(Ok(a), Ok(b)).same_image, Some(false));
        let c = compare_bytes(Ok(b"not a jpeg".to_vec()), Ok(b"not a jpeg".to_vec()));
        assert_eq!(c.same_image, None);
    }

    fn words(w: &[&str]) -> Vec<String> {
        w.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn rewrites_keywords_in_xmp_and_iptc() {
        let original = tagged_jpeg(&["Diane"], &["Diane"], b"pixels");
        let updated = set_keywords(&original, &words(&["Diane", "Disey & co"])).unwrap();
        let c = compare_bytes(Ok(updated.clone()), Ok(original.clone()));
        assert_eq!(c.first.keywords, vec!["Diane", "Disey & co"]);
        assert_eq!(c.same_image, Some(true));
        assert_eq!(iptc_keywords(&updated), vec!["Diane", "Disey & co"]);
        // The image tables and scan are byte-for-byte the same, SOS header included.
        let tail = |b: &[u8]| b[b.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap()..].to_vec();
        assert_eq!(tail(&updated), tail(&original));
    }

    #[test]
    fn adds_keywords_where_there_were_none() {
        let mut no_xmp = vec![0xFF, 0xD8];
        no_xmp.extend(segment_bytes(0xE0, b"JFIF\0").unwrap());
        no_xmp.extend(segment_bytes(0xDB, b"tables").unwrap());
        no_xmp.extend([0xFF, 0xDA, 0, 8, 1, 1, 0, 0, 0x3F, 0]);
        no_xmp.extend(b"scan\xFF\xD9");
        let updated = set_keywords(&no_xmp, &words(&["Disey"])).unwrap();
        let c = compare_bytes(Ok(updated), Ok(no_xmp));
        assert_eq!(c.first.keywords, vec!["Disey"]);
        assert_eq!(c.same_image, Some(true));

        let packet = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmp:Rating="3"/></rdf:RDF></x:xmpmeta>"#;
        let out = xmp_with_keywords(packet, &words(&["a", "b"])).unwrap();
        let fields = xmp_fields(out.as_bytes());
        assert_eq!(fields.get("dc:subject").map(String::as_str), Some("a, b"));
        assert_eq!(fields.get("xmp:Rating").map(String::as_str), Some("3"));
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
