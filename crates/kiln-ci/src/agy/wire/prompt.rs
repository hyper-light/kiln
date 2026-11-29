//! A36: what a prompt gives agy of its attachments (ACP:329-545). The message names every attachment's path
//! (packages/provider-core/src/server/attachmentPrompt.ts:160-183); what agy can take in itself also goes as a block
//! after it, in the order the attachments came.

use base64::Engine as _;
use serde_json::{Value, json};

use super::files::{Files, Parts, Stat, utf8};
use super::{Agent, RpcError, trim};
use crate::agy::Os;

/// An attachment, as kiln saved it on agy's machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attachment<'a> {
    /// Attached as an image, else as a file.
    pub image: bool,
    pub name: &'a str,
    pub mime: &'a str,
    /// Where kiln saved it; none where it couldn't.
    pub path: Option<&'a str>,
    /// Pasted text, which stays out of agy's own context (ACP:426-430).
    pub pasted: bool,
}

/// ACP:329.
const IMAGE_TYPES: [&str; 4] = ["image/bmp", "image/jpeg", "image/png", "image/webp"];
/// ACP:330-342.
const AUDIO_TYPES: [&str; 11] = ["audio/aac", "audio/flac", "audio/mp3", "audio/mpeg", "audio/mp4", "audio/m4a", "audio/x-m4a", "audio/ogg", "audio/wav", "audio/x-wav", "audio/webm"];
/// ACP:344-353.
const TEXT_TYPES: [&str; 8] = ["application/json", "application/ld+json", "application/javascript", "application/typescript", "application/xml", "application/yaml", "application/x-yaml", "application/x-sh"];
/// ACP:354-402.
const TEXT_EXTENSIONS: [&str; 47] = [
    ".txt", ".md", ".mdx", ".json", ".jsonl", ".yaml", ".yml", ".toml", ".xml", ".csv", ".tsv", ".js", ".jsx", ".mjs", ".cjs", ".ts", ".tsx", ".html", ".css", ".scss", ".less", ".py", ".rs", ".go", ".java", ".kt", ".swift", ".c", ".h",
    ".cc", ".cpp", ".hpp", ".cs", ".rb", ".php", ".sh", ".bash", ".zsh", ".sql", ".graphql", ".svelte", ".vue", ".log", ".diff", ".patch", ".ini", ".conf",
];
/// `PROVIDER_SEND_TURN_MAX_IMAGE_BYTES` (packages/contracts/src/chatAttachment.ts:15).
const IMAGE_MAX: u64 = 10 * 1024 * 1024;
/// ACP:343.
const AUDIO_MAX: u64 = 20 * 1024 * 1024;
/// ACP:403.
const TEXT_MAX: u64 = 1024 * 1024;
/// `PROVIDER_SEND_TURN_MAX_FILE_BYTES` (packages/contracts/src/chatAttachment.ts:17; ACP:404).
const TOTAL_MAX: u64 = 50 * 1024 * 1024;

/// The message with a line for each attachment, as upstream writes one (attachmentPrompt.ts:168-182).
pub fn with_notes(text: &str, attachments: &[Attachment<'_>]) -> String {
    let mut out = text.to_owned();
    for a in attachments {
        let Some(path) = a.path else { continue };
        let note = format!("[Attached {} \"{}\" is saved at: {path}]", if a.image { "image" } else { "file" }, a.name);
        out = if out.is_empty() { note } else { format!("{out}\n\n{note}") };
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sort {
    Image,
    Audio,
    Pdf,
    Text,
}

/// A36: the blocks that follow the message for `attachments`, given what `agent` takes in itself, or the prompt's
/// refusal (`-32602`). Every attachment must be a file kiln can read, even one that goes as its path alone; the
/// rest go as their path alone, and a file past its limit or the total does too, while an image past them refuses
/// the prompt (ACP:406-545; ADAPT:228-238). `text` is the message the blocks follow.
pub fn blocks(os: Os, text: &str, attachments: &[Attachment<'_>], agent: &Agent, files: &dyn Files) -> Result<Vec<Value>, RpcError> {
    let mut blocks = Vec::new();
    let mut total: u64 = 0;
    for a in attachments {
        let mime = a.mime.split(';').next().map(trim).unwrap_or_default().to_lowercase();
        let extension = a.name.rfind('.').filter(|&i| i > 0).and_then(|i| a.name.get(i..)).map(str::to_lowercase).unwrap_or_default();
        let sort = if a.image {
            IMAGE_TYPES.contains(&mime.as_str()).then_some(Sort::Image)
        } else if AUDIO_TYPES.contains(&mime.as_str()) {
            Some(Sort::Audio)
        } else if mime == "application/pdf" {
            Some(Sort::Pdf)
        } else if mime.starts_with("text/") || TEXT_TYPES.contains(&mime.as_str()) || TEXT_EXTENSIONS.contains(&extension.as_str()) {
            Some(Sort::Text)
        } else {
            None
        };
        let native = match sort {
            _ if a.pasted && !a.image => None,
            Some(Sort::Image) if agent.image => sort,
            Some(Sort::Audio) if agent.audio => sort,
            Some(Sort::Pdf | Sort::Text) if agent.embedded => sort,
            _ => None,
        };
        let path = a.path.ok_or_else(|| RpcError::invalid_params(format!("Invalid attachment '{}'.", a.name)))?;
        let unread = || RpcError::invalid_params(format!("Could not read attachment '{}'.", a.name));
        let Some(Stat::File { size }) = files.stat(path) else { return Err(unread()) };
        let Some(sort) = native else { continue };
        let limit = match sort {
            Sort::Image => IMAGE_MAX,
            Sort::Audio => AUDIO_MAX,
            Sort::Pdf => TOTAL_MAX,
            Sort::Text => TEXT_MAX,
        };
        if sort != Sort::Image && (size > limit || total.saturating_add(size) > TOTAL_MAX) {
            continue;
        }
        total = total.saturating_add(size);
        if size > limit || total > TOTAL_MAX {
            return Err(RpcError::invalid_params(format!("Image '{}' is too large. Antigravity accepts images up to 10 MiB and 50 MiB of native attachments per message.", a.name)));
        }
        let uri = file_url(os, path).ok_or_else(|| RpcError::invalid_params(format!("Invalid attachment '{}'.", a.name)))?;
        if sort == Sort::Pdf {
            // Keys as the schema orders them (packages/effect-acp/src/_generated/schema.gen.ts:5343-5388).
            blocks.push(json!({"type": "resource_link", "name": a.name, "uri": uri, "mimeType": mime, "size": size}));
            continue;
        }
        let bytes = files.read(path, limit.saturating_add(1)).ok_or_else(unread)?;
        let read = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        total = total.saturating_add(read).saturating_sub(size);
        if read > limit || total > TOTAL_MAX {
            return Err(RpcError::invalid_params(format!("Attachment '{}' changed while being read and is too large.", a.name)));
        }
        let data = || base64::engine::general_purpose::STANDARD.encode(&bytes);
        match sort {
            Sort::Image => {
                // Magic-byte sniffing overrides declared MIME when recognized (ACP:533-557;
                // packages/shared/src/image.ts:53-66).
                let sniffed = sniff_image_mime(&bytes).unwrap_or(mime.as_str());
                blocks.push(json!({"type": "image", "data": data(), "mimeType": sniffed}));
            }
            Sort::Audio => blocks.push(json!({"type": "audio", "data": data(), "mimeType": mime})),
            Sort::Pdf | Sort::Text => {
                // Non-UTF-8 or NUL-bearing text files fall back to their path-only reference in the
                // message instead of rejecting the whole prompt (ACP:533-557).
                let Some(text) = decode(&bytes).1.filter(|t| !t.contains('\0')) else {
                    total = total.saturating_sub(read);
                    continue;
                };
                // `TextResourceContents`' order (packages/effect-acp/src/_generated/schema.gen.ts:2418-2438).
                blocks.push(json!({"type": "resource", "resource": {"text": text, "uri": uri, "mimeType": mime}}));
            }
        }
    }
    if blocks.is_empty() && trim(text).is_empty() {
        return Err(RpcError::invalid_params("A turn requires text or supported attachments."));
    }
    Ok(blocks)
}

/// Sniffs common raster image MIME types from magic bytes (packages/shared/src/image.ts:53-66).
fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.get(..4) == Some(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return Some("image/webp");
    }
    None
}

/// A text file's encoding by its byte-order mark, and its text, strictly decoded without the mark (ACP:518-530).
fn decode(bytes: &[u8]) -> (&'static str, Option<String>) {
    let utf16 = |rest: &[u8], le: bool| -> Option<String> {
        let (pairs, odd) = rest.as_chunks::<2>();
        if !odd.is_empty() {
            return None;
        }
        let units = pairs.iter().map(|&pair| if le { u16::from_le_bytes(pair) } else { u16::from_be_bytes(pair) });
        char::decode_utf16(units).collect::<Result<String, _>>().ok()
    };
    match bytes {
        [0xff, 0xfe, rest @ ..] => ("UTF-16LE", utf16(rest, true)),
        [0xfe, 0xff, rest @ ..] => ("UTF-16BE", utf16(rest, false)),
        _ => ("UTF-8", utf8(bytes).map(str::to_owned)),
    }
}

/// Node's `url.pathToFileURL` for an absolute path, as upstream makes an attachment's URI (ACP:488-493;
/// .repos/effect/packages/platform/node-shared/src/NodePath.ts:30-38). Its escapes were taken from Node 24.21.0.
pub fn file_url(os: Os, path: &str) -> Option<String> {
    let parts = Parts::of(os, path)?;
    let mut names = parts.names.clone();
    if path.ends_with('/') || (os == Os::Windows && path.ends_with('\\')) {
        names.push(String::new());
    }
    let tail: String = names.iter().map(|n| escape(n)).collect::<Vec<_>>().join("/");
    match os {
        Os::Linux | Os::Macos => Some(format!("file:///{tail}")),
        Os::Windows => {
            let root = parts.root.trim_end_matches('\\');
            if let Some(share) = root.strip_prefix("\\\\") {
                let (server, share) = share.split_once('\\')?;
                if !server.is_ascii() {
                    return None;
                }
                Some(format!("file://{}/{}/{tail}", server.to_ascii_lowercase(), escape(share)))
            } else {
                Some(format!("file:///{root}/{tail}"))
            }
        }
    }
}

/// What Node's `pathToFileURL` keeps of a name: the rest is percent-encoded as UTF-8, `\` included.
fn escape(name: &str) -> String {
    let mut out = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"-._!$&'()*+,;=@:".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::files::tests::Fake;
    use super::*;

    fn caps(image: bool, audio: bool, embedded: bool) -> Agent {
        Agent { image, audio, embedded, ..Agent::default() }
    }

    fn file<'a>(name: &'a str, mime: &'a str, path: &'a str) -> Attachment<'a> {
        Attachment { image: false, name, mime, path: Some(path), pasted: false }
    }

    fn image<'a>(name: &'a str, mime: &'a str, path: &'a str) -> Attachment<'a> {
        Attachment { image: true, ..file(name, mime, path) }
    }

    fn files_of<const N: usize>(files: [(&str, Vec<u8>); N]) -> Fake {
        let mut fake = Fake::default();
        for (path, bytes) in files {
            fake.files.insert(path.to_owned(), bytes);
        }
        fake
    }

    const ALL: (bool, bool, bool) = (true, true, true);

    fn run(fake: &Fake, attachments: &[Attachment<'_>], (i, a, e): (bool, bool, bool)) -> Result<Vec<Value>, RpcError> {
        blocks(Os::Linux, "Look.", attachments, &caps(i, a, e), fake)
    }

    #[test]
    fn agy_t3code_a36_an_image_goes_as_its_bytes() {
        // ACP test :346-366.
        let png = b"\x89PNG\r\n\x1a\n".to_vec();
        let fake = files_of([("/a/screen.png", png.clone())]);
        let got = run(&fake, &[image("screen.png", "image/png", "/a/screen.png")], ALL);
        assert_eq!(got, Ok(vec![json!({"type": "image", "data": base64::engine::general_purpose::STANDARD.encode(&png), "mimeType": "image/png"})]));
    }

    #[test]
    fn agy_t3code_a36_text_in_utf8_or_utf16_goes_embedded_without_its_mark() {
        // ACP test :368-398: the same source in three encodings, the mark dropped.
        let source = "  const name = \"caf\u{e9} \u{1f680}\";\r\n";
        let le: Vec<u8> = [0xff, 0xfe].into_iter().chain(source.encode_utf16().flat_map(u16::to_le_bytes)).collect();
        let be: Vec<u8> = [0xfe, 0xff].into_iter().chain(source.encode_utf16().flat_map(u16::to_be_bytes)).collect();
        for bytes in [source.as_bytes().to_vec(), le, be] {
            let fake = files_of([("/a/example.tsx", bytes)]);
            let got = blocks(Os::Linux, "", &[file("example.tsx", "application/octet-stream", "/a/example.tsx")], &caps(true, true, true), &fake);
            assert_eq!(got, Ok(vec![json!({"type": "resource", "resource": {"uri": "file:///a/example.tsx", "mimeType": "application/octet-stream", "text": source}})]));
        }
    }

    #[test]
    fn agy_t3code_a36_what_agy_cant_take_goes_as_its_path_alone() {
        // ACP test :422-462: path-only files spend nothing of the total, and a 50 MiB PDF still fits.
        let big = |n: u64| vec![0u8; usize::try_from(n).unwrap_or(0)];
        let mib = 1024 * 1024;
        for (name, mime, size) in [("archive.zip", "application/zip", 50 * mib), ("clip.mp4", "video/mp4", 50 * mib), ("recording.aiff", "audio/aiff", 50 * mib), ("large.pdf", "application/pdf", 75 * mib), ("large.txt", "text/plain", mib + 1), ("large.wav", "audio/wav", 20 * mib + 1)] {
            let fake = files_of([("/a/upload", big(size)), ("/a/report.pdf", big(50 * mib))]);
            let got = run(&fake, &[file(name, mime, "/a/upload"), file("report.pdf", "application/pdf", "/a/report.pdf")], ALL);
            assert_eq!(got, Ok(vec![json!({"type": "resource_link", "uri": "file:///a/report.pdf", "name": "report.pdf", "mimeType": "application/pdf", "size": 50 * mib})]), "{name}");
        }
        // :400-420: pasted text.
        let fake = files_of([("/a/pasted-text.txt", b"A very large crash report".to_vec())]);
        assert_eq!(run(&fake, &[Attachment { pasted: true, ..file("pasted-text.txt", "text/plain", "/a/pasted-text.txt") }], ALL), Ok(vec![]));
        // :464-509 and :538-560: what isn't negotiated, and an image type agy doesn't take.
        let fake = files_of([("/a/1", b"pixels".to_vec()), ("/a/2", b"GIF89a".to_vec()), ("/a/3", b"%PDF-1.7".to_vec()), ("/a/4", b"hello".to_vec()), ("/a/5", b"RIFF".to_vec())]);
        let all = [image("screen.png", "image/png", "/a/1"), image("animation.gif", "image/gif", "/a/2"), file("report.pdf", "application/pdf", "/a/3"), file("example.tsx", "application/octet-stream", "/a/4"), file("audio.wav", "audio/wav", "/a/5")];
        assert_eq!(run(&fake, &all, (false, false, false)), Ok(vec![]));
        assert_eq!(run(&fake, &all[1..2], (true, false, false)), Ok(vec![]));
    }

    #[test]
    fn agy_t3code_a36_audio_types_are_read_without_their_parameters() {
        // ACP test :511-536.
        let bytes = b"RIFF....WAVEfmt ".to_vec();
        for mime in ["audio/wav", "audio/wav;codecs=1", "Audio/WAV \t; codecs=1"] {
            let fake = files_of([("/a/recording.wav", bytes.clone())]);
            assert_eq!(run(&fake, &[file("recording.wav", mime, "/a/recording.wav")], ALL), Ok(vec![json!({"type": "audio", "data": base64::engine::general_purpose::STANDARD.encode(&bytes), "mimeType": "audio/wav"})]), "{mime}");
        }
    }

    #[test]
    fn agy_t3code_a36_pdfs_past_the_total_go_as_their_path_and_images_refuse() {
        let mib: usize = 1024 * 1024;
        // ACP test :581-630.
        let fake2 = files_of([("/a/report.pdf", vec![0u8; 25 * mib]), ("/a/second.pdf", vec![0u8; 25 * mib])]);
        let pdfs = [file("report.pdf", "application/pdf", "/a/report.pdf"), file("second.pdf", "application/pdf", "/a/second.pdf")];
        assert_eq!(run(&fake2, &pdfs, ALL).map(|b| b.len()), Ok(2));
        let fake3 = files_of([("/a/report.pdf", vec![0u8; 25 * mib]), ("/a/second.pdf", vec![0u8; 25 * mib + 1])]);
        assert_eq!(run(&fake3, &pdfs, ALL).map(|b| b.len()), Ok(1));
        // :562-579 and :632-649: an image over 10 MiB, or one past a full budget, refuses the prompt.
        let fake = files_of([("/a/screen.png", vec![0u8; 10 * mib + 1]), ("/a/report.pdf", vec![0u8; 50 * mib]), ("/a/small.png", vec![1])]);
        let refused = |got: Result<Vec<Value>, RpcError>| got.err().map(|e| (e.code, e.message.contains("is too large")));
        assert_eq!(refused(run(&fake, &[image("screen.png", "image/png", "/a/screen.png")], ALL)), Some((-32602, true)));
        assert_eq!(refused(run(&fake, &[file("report.pdf", "application/pdf", "/a/report.pdf"), image("small.png", "image/png", "/a/small.png")], ALL)), Some((-32602, true)));
    }

    #[test]
    fn agy_t3code_a36_binary_text_falls_back_to_path_only_and_missing_files_refuse() {
        // ACP:533-557: non-UTF-8 / NUL-containing text attachments fall back to path-only and refund
        // their byte budget so subsequent attachments still fit.
        let mib: usize = 1024 * 1024;
        for bytes in [vec![0x80], vec![0xff, 0xfe, 0x61], vec![0xfe, 0xff, 0x00, 0x00], vec![0x61, 0, 0x62]] {
            let fake = files_of([("/a/example.tsx", bytes)]);
            let got = run(&fake, &[file("example.tsx", "application/octet-stream", "/a/example.tsx")], ALL);
            assert_eq!(got, Ok(vec![]), "binary text attachment stays path-only");
        }
        let binary_text: Vec<u8> = std::iter::once(0u8).chain(std::iter::repeat_n(0x80, 1023)).collect();
        let fake = files_of([("/a/example.tsx", binary_text), ("/a/report.pdf", vec![0u8; 50 * mib])]);
        let got = run(&fake, &[file("example.tsx", "text/plain", "/a/example.tsx"), file("report.pdf", "application/pdf", "/a/report.pdf")], ALL);
        assert_eq!(got.map(|b| b.len()), Ok(1), "binary fallback refunds attachment byte budget");
        // :708-724: a missing upload refuses the prompt rather than sending the rest.
        let got = run(&Fake::default(), &[image("screen.png", "image/png", "/a/screen.png")], ALL);
        assert_eq!(got.err().map(|e| (e.code, e.message)), Some((-32602, "Could not read attachment 'screen.png'.".to_owned())));
        assert_eq!(run(&Fake::default(), &[file("x.zip", "application/zip", "/a/x.zip")], (false, false, false)).err().map(|e| e.code), Some(-32602), "a path-only one too");
    }

    #[test]
    fn agy_t3code_a36_image_mime_is_sniffed_from_magic_bytes() {
        // packages/shared/src/image.ts:53-66: magic bytes override a mismatched declared MIME.
        let samples: [(&[u8], &str); 4] = [
            (b"\x89PNG\r\n\x1a\nrest", "image/png"),
            (b"\xff\xd8\xff\xe0jpeg", "image/jpeg"),
            (b"GIF89a...", "image/gif"),
            (b"RIFF1234WEBPvp8 ", "image/webp"),
        ];
        for (bytes, expected) in samples {
            let fake = files_of([("/a/img.png", bytes.to_vec())]);
            let got = run(&fake, &[image("img.png", "image/png", "/a/img.png")], ALL);
            assert_eq!(got, Ok(vec![json!({"type": "image", "data": base64::engine::general_purpose::STANDARD.encode(bytes), "mimeType": expected})]), "{expected}");
        }
    }

    #[test]
    fn agy_t3code_a36_blocks_put_their_keys_in_their_schemas_order() {
        // packages/effect-acp/src/_generated/schema.gen.ts:5343-5388 (a link), 2418-2438 (text), and 5264-5342 (image).
        let fake = files_of([("/a/r.pdf", b"%PDF-1.7".to_vec()), ("/a/t.md", b"# T".to_vec()), ("/a/i.png", b"png".to_vec())]);
        let all = [file("r.pdf", "application/pdf", "/a/r.pdf"), file("t.md", "text/markdown", "/a/t.md"), image("i.png", "image/png", "/a/i.png")];
        assert_eq!(
            run(&fake, &all, ALL).map(|b| Value::Array(b).to_string()),
            Ok(concat!(
                r#"[{"type":"resource_link","name":"r.pdf","uri":"file:///a/r.pdf","mimeType":"application/pdf","size":8},"#,
                r##"{"type":"resource","resource":{"text":"# T","uri":"file:///a/t.md","mimeType":"text/markdown"}},"##,
                r#"{"type":"image","data":"cG5n","mimeType":"image/png"}]"#
            )
            .to_owned())
        );
    }

    #[test]
    fn agy_t3code_a36_the_message_names_every_attachments_path() {
        let all = [image("screen.png", "image/png", "/a/1-screen.png"), file("notes.txt", "text/plain", "/a/2-notes.txt")];
        assert_eq!(with_notes("Look.", &all), "Look.\n\n[Attached image \"screen.png\" is saved at: /a/1-screen.png]\n\n[Attached file \"notes.txt\" is saved at: /a/2-notes.txt]");
        assert_eq!(with_notes("", &all[..1]), "[Attached image \"screen.png\" is saved at: /a/1-screen.png]");
    }

    #[test]
    fn agy_t3code_a36_file_urls_are_nodes_on_each_platform() {
        // node 24.21.0, `url.pathToFileURL(path, {windows})` (docs/research/agy-t3code: wire vectors).
        for (path, url) in [
            ("/w/a b.txt", "file:///w/a%20b.txt"),
            ("/w/#?%.md", "file:///w/%23%3F%25.md"),
            ("/w/\u{e9}\u{1f680}.ts", "file:///w/%C3%A9%F0%9F%9A%80.ts"),
            ("/w/a\\b", "file:///w/a%5Cb"),
            ("/w/^[]|~{}`\"<>'!$&()*+,;=@:.txt", "file:///w/%5E%5B%5D%7C%7E%7B%7D%60%22%3C%3E'!$&()*+,;=@:.txt"),
            ("/w/tab\there\nnl\rcr", "file:///w/tab%09here%0Anl%0Dcr"),
            ("/w/dir/", "file:///w/dir/"),
            ("/w/\u{1}ctl\u{7f}", "file:///w/%01ctl%7F"),
            ("/w//x/./y/../z", "file:///w/x/z"),
        ] {
            assert_eq!(file_url(Os::Linux, path).as_deref(), Some(url), "{path}");
        }
        for (path, url) in [
            (r"C:\Users\ada\a b.txt", "file:///C:/Users/ada/a%20b.txt"),
            (r"C:\w\#?%.md", "file:///C:/w/%23%3F%25.md"),
            ("C:\\w\\\u{e9}.ts", "file:///C:/w/%C3%A9.ts"),
            (r"\\server\share\x y.txt", "file://server/share/x%20y.txt"),
            (r"c:\w\^[]|~{}`.txt", "file:///c:/w/%5E%5B%5D%7C%7E%7B%7D%60.txt"),
            ("C:/w/fwd.txt", "file:///C:/w/fwd.txt"),
            (r"C:\w\dir\", "file:///C:/w/dir/"),
            (r"C:\w\.\a\..\b", "file:///C:/w/b"),
        ] {
            assert_eq!(file_url(Os::Windows, path).as_deref(), Some(url), "{path}");
        }
        assert_eq!(file_url(Os::Linux, "relative/x"), None);
    }
}
