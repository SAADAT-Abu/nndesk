//! Resolution of macOS `.app` English display names: `CFBundleDisplayName` / `CFBundleName` in
//! `InfoPlist.strings` (text / UTF-16 / binary plist) and
//! `InfoPlist.loctable` (binary or XML plist).
//!
//! Design trade-off: every parse function is pure (bytes in, name out), independent of macOS APIs,
//! testable with fake data on any platform;
//! no plist dependency is added, only the needed subset (strings and dictionaries) is implemented,
//! and unrecognized structures always return `None` instead of guessing.
//!
//! @author kongweiguang

use std::{fs, path::Path};

/// Size cap of localized resource files allowed to be read, so abnormally large files do not slow
/// down enumeration.
const MAX_RESOURCE_BYTES: u64 = 1024 * 1024;

/// Maximum nesting depth of binary plist parsing.
const MAX_PLIST_DEPTH: usize = 6;

/// Language keys in `InfoPlist.loctable` treated as English, in priority order.
const ENGLISH_LANGUAGE_KEYS: [&str; 5] = ["en", "English", "en_US", "en_GB", "Base"];

/// English localized resource directory names, in priority order.
const ENGLISH_LPROJ_DIRS: [&str; 3] = ["en.lproj", "English.lproj", "Base.lproj"];

/// Display name keys take priority over internal name keys.
const NAME_KEYS: [&str; 2] = ["CFBundleDisplayName", "CFBundleName"];

/// Lightweight plist value: only strings and dictionaries are kept, and other types fold into
/// `Other`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PlistValue {
    Str(String),
    Dict(Vec<(String, PlistValue)>),
    Other,
}

impl PlistValue {
    /// Looks up a child value by key in a dictionary value; returns `None` for non-dictionaries.
    pub fn get(&self, key: &str) -> Option<&PlistValue> {
        match self {
            Self::Dict(items) => items.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// Reads a string value.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(text) => Some(text.as_str()),
            _ => None,
        }
    }
}

/// Reads the English localized `CFBundleDisplayName` / `CFBundleName` inside a `.app` bundle,
/// returning `None` when missing or unparsable.
pub fn read_app_english_name(app_dir: &Path) -> Option<String> {
    let resources = app_dir.join("Contents").join("Resources");
    for lproj in ENGLISH_LPROJ_DIRS {
        let base = resources.join(lproj);
        if let Some(bytes) = read_limited(&base.join("InfoPlist.strings"))
            && let Some(name) = parse_info_plist_strings_name(&bytes)
        {
            return Some(name);
        }
    }
    let loctable = read_limited(&resources.join("InfoPlist.loctable"))?;
    parse_loctable_english_name(&loctable)
}

/// Reads the bytes of a resource file not exceeding the cap.
fn read_limited(path: &Path) -> Option<Vec<u8>> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_RESOURCE_BYTES {
        return None;
    }
    fs::read(path).ok()
}

/// Parses the app's English name from `InfoPlist.strings` bytes (UTF-8 / UTF-16 with BOM / binary
/// plist).
pub fn parse_info_plist_strings_name(bytes: &[u8]) -> Option<String> {
    if bytes.starts_with(b"bplist00") {
        return pick_name(&parse_bplist(bytes)?);
    }
    let text = decode_text(bytes)?;
    let pairs = parse_strings_pairs(&text);
    NAME_KEYS.iter().find_map(|key| {
        pairs
            .iter()
            .find(|(k, v)| k == key && !v.trim().is_empty())
            .map(|(_, v)| v.trim().to_owned())
    })
}

/// Parses the app's English name from `InfoPlist.loctable` (binary or XML plist, top level language
/// -> dictionary).
pub fn parse_loctable_english_name(bytes: &[u8]) -> Option<String> {
    if bytes.starts_with(b"bplist00") {
        let root = parse_bplist(bytes)?;
        return ENGLISH_LANGUAGE_KEYS
            .iter()
            .find_map(|lang| root.get(lang).and_then(pick_name));
    }
    let text = decode_text(bytes)?;
    ENGLISH_LANGUAGE_KEYS.iter().find_map(|lang| {
        let section = xml_dict_after_key(&text, lang)?;
        NAME_KEYS
            .iter()
            .find_map(|key| xml_string_after_key(section, key))
    })
}

/// Takes a non-empty string from a dictionary value by `CFBundleDisplayName` > `CFBundleName`.
fn pick_name(dict: &PlistValue) -> Option<String> {
    NAME_KEYS.iter().find_map(|key| {
        dict.get(key)
            .and_then(PlistValue::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    })
}

/// Decodes bytes into text by BOM (UTF-8 / UTF-16LE / UTF-16BE), returning `None` when undecodable.
fn decode_text(bytes: &[u8]) -> Option<String> {
    let decode_utf16 = |body: &[u8], big_endian: bool| -> Option<String> {
        if !body.len().is_multiple_of(2) {
            return None;
        }
        let units: Vec<u16> = body
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| {
                if big_endian {
                    u16::from_be_bytes(pair)
                } else {
                    u16::from_le_bytes(pair)
                }
            })
            .collect();
        String::from_utf16(&units).ok()
    };
    if let Some(body) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        decode_utf16(body, false)
    } else if let Some(body) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        decode_utf16(body, true)
    } else {
        let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        String::from_utf8(body.to_vec()).ok()
    }
}

/// Parses old-style `.strings` text (`"key" = "value";`, supporting comments, escapes and unquoted
/// identifiers) into a list of key/value pairs.
pub fn parse_strings_pairs(text: &str) -> Vec<(String, String)> {
    let chars: Vec<char> = text.chars().collect();
    let mut pos = 0usize;
    let mut pairs = Vec::new();
    while pos < chars.len() {
        skip_blank_and_comments(&chars, &mut pos);
        let Some(key) = read_strings_token(&chars, &mut pos) else {
            pos += 1;
            continue;
        };
        skip_blank_and_comments(&chars, &mut pos);
        if chars.get(pos) != Some(&'=') {
            continue;
        }
        pos += 1;
        skip_blank_and_comments(&chars, &mut pos);
        let Some(value) = read_strings_token(&chars, &mut pos) else {
            continue;
        };
        skip_blank_and_comments(&chars, &mut pos);
        if chars.get(pos) == Some(&';') {
            pos += 1;
        }
        pairs.push((key, value));
    }
    pairs
}

/// Skips whitespace, `/* */` and `//` comments.
fn skip_blank_and_comments(chars: &[char], pos: &mut usize) {
    loop {
        while chars.get(*pos).is_some_and(|c| c.is_whitespace()) {
            *pos += 1;
        }
        match (chars.get(*pos), chars.get(*pos + 1)) {
            (Some('/'), Some('*')) => {
                *pos += 2;
                while *pos < chars.len()
                    && !(chars[*pos] == '*' && chars.get(*pos + 1) == Some(&'/'))
                {
                    *pos += 1;
                }
                *pos = (*pos + 2).min(chars.len());
            }
            (Some('/'), Some('/')) => {
                while *pos < chars.len() && chars[*pos] != '\n' {
                    *pos += 1;
                }
            }
            _ => return,
        }
    }
}

/// Reads a quoted string or unquoted identifier, without moving the cursor and returning `None`
/// when it cannot read one.
fn read_strings_token(chars: &[char], pos: &mut usize) -> Option<String> {
    match chars.get(*pos)? {
        '"' => {
            *pos += 1;
            let mut out = String::new();
            while let Some(&c) = chars.get(*pos) {
                *pos += 1;
                match c {
                    '"' => return Some(out),
                    '\\' => {
                        let esc = *chars.get(*pos)?;
                        *pos += 1;
                        match esc {
                            'n' => out.push('\n'),
                            't' => out.push('\t'),
                            'r' => out.push('\r'),
                            'u' | 'U' => {
                                let hex: String = chars.iter().skip(*pos).take(4).collect();
                                if let Some(ch) =
                                    u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32)
                                {
                                    out.push(ch);
                                    *pos += 4;
                                }
                            }
                            other => out.push(other),
                        }
                    }
                    other => out.push(other),
                }
            }
            None
        }
        c if c.is_alphanumeric() || *c == '_' || *c == '.' || *c == '-' => {
            let start = *pos;
            while chars
                .get(*pos)
                .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '-' | '$' | '/'))
            {
                *pos += 1;
            }
            Some(chars[start..*pos].iter().collect())
        }
        _ => None,
    }
}

/// Locates the inner text of the first `<dict>...</dict>` after `<key>KEY</key>` (nested same-named
/// dictionaries are not supported, which is enough for loctable).
fn xml_dict_after_key<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let marker = format!("<key>{key}</key>");
    let after = &text[text.find(&marker)? + marker.len()..];
    let dict_start = after.find("<dict>")? + "<dict>".len();
    let rest = &after[dict_start..];
    let end = rest.find("</dict>")?;
    Some(&rest[..end])
}

/// Locates the `<string>...</string>` right after `<key>KEY</key>` and unescapes entities, treating
/// an empty string as missing.
fn xml_string_after_key(text: &str, key: &str) -> Option<String> {
    let marker = format!("<key>{key}</key>");
    let after = &text[text.find(&marker)? + marker.len()..];
    let start = after.find("<string>")?;
    // If the next `<key>` appears first after the key, that key's value is not a string.
    if after.find("<key>").is_some_and(|k| k < start) {
        return None;
    }
    let rest = &after[start + "<string>".len()..];
    let value = unescape_xml(&rest[..rest.find("</string>")?]);
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Unescapes the five predefined XML entities.
fn unescape_xml(raw: &str) -> String {
    raw.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Parses a binary plist (`bplist00`) into a lightweight value tree; returns `None` for illegal
/// formats, out-of-bounds access or too deep nesting.
pub fn parse_bplist(bytes: &[u8]) -> Option<PlistValue> {
    if !bytes.starts_with(b"bplist00") || bytes.len() < 8 + 32 {
        return None;
    }
    let trailer = &bytes[bytes.len() - 32..];
    let offset_size = usize::from(trailer[6]);
    let ref_size = usize::from(trailer[7]);
    let num_objects = be_uint(&trailer[8..16])?;
    let top_object = be_uint(&trailer[16..24])?;
    let table_offset = be_uint(&trailer[24..32])?;
    if !(1..=8).contains(&offset_size) || !(1..=8).contains(&ref_size) || top_object >= num_objects
    {
        return None;
    }
    let reader = BplistReader {
        bytes,
        offset_size,
        ref_size,
        num_objects,
        table_offset,
    };
    reader.object(top_object, 0)
}

/// Big-endian unsigned integer decoding (at most 8 bytes).
fn be_uint(slice: &[u8]) -> Option<usize> {
    if slice.is_empty() || slice.len() > 8 {
        return None;
    }
    let value = slice.iter().fold(0u64, |acc, b| (acc << 8) | u64::from(*b));
    usize::try_from(value).ok()
}

/// Binary plist read context.
struct BplistReader<'a> {
    bytes: &'a [u8],
    offset_size: usize,
    ref_size: usize,
    num_objects: usize,
    table_offset: usize,
}

impl BplistReader<'_> {
    /// Parses one object by object index; every slice access is bounds checked.
    fn object(&self, index: usize, depth: usize) -> Option<PlistValue> {
        if depth > MAX_PLIST_DEPTH || index >= self.num_objects {
            return None;
        }
        let entry = self
            .table_offset
            .checked_add(index.checked_mul(self.offset_size)?)?;
        let offset = be_uint(
            self.bytes
                .get(entry..entry.checked_add(self.offset_size)?)?,
        )?;
        let marker = *self.bytes.get(offset)?;
        let (kind, info) = (marker >> 4, usize::from(marker & 0x0F));
        match kind {
            0x5 | 0x6 => {
                let (len, body) = self.length(offset, info)?;
                if kind == 0x5 {
                    let raw = self.bytes.get(body..body.checked_add(len)?)?;
                    Some(PlistValue::Str(String::from_utf8_lossy(raw).into_owned()))
                } else {
                    let raw = self
                        .bytes
                        .get(body..body.checked_add(len.checked_mul(2)?)?)?;
                    let units: Vec<u16> = raw
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|&p| u16::from_be_bytes(p))
                        .collect();
                    Some(PlistValue::Str(String::from_utf16_lossy(&units)))
                }
            }
            0xD => {
                let (count, body) = self.length(offset, info)?;
                let mut items = Vec::new();
                for i in 0..count {
                    let key_ref = self.reference(body, i)?;
                    let value_ref = self.reference(body, count.checked_add(i)?)?;
                    let PlistValue::Str(key) = self.object(key_ref, depth + 1)? else {
                        return None;
                    };
                    items.push((key, self.object(value_ref, depth + 1)?));
                }
                Some(PlistValue::Dict(items))
            }
            _ => Some(PlistValue::Other),
        }
    }

    /// Reads an object length: a low nibble under 15 is the length directly, otherwise an integer
    /// object follows; returns (length, payload start).
    fn length(&self, offset: usize, info: usize) -> Option<(usize, usize)> {
        if info != 0x0F {
            return Some((info, offset + 1));
        }
        let int_marker = *self.bytes.get(offset + 1)?;
        if int_marker >> 4 != 0x1 {
            return None;
        }
        let width = 1usize << (int_marker & 0x0F);
        if width > 8 {
            return None;
        }
        let start = offset + 2;
        let value = be_uint(self.bytes.get(start..start.checked_add(width)?)?)?;
        Some((value, start + width))
    }

    /// Reads the `slot`th object reference in a dictionary object payload.
    fn reference(&self, body: usize, slot: usize) -> Option<usize> {
        let start = body.checked_add(slot.checked_mul(self.ref_size)?)?;
        be_uint(self.bytes.get(start..start.checked_add(self.ref_size)?)?)
    }
}
