//! MAN-645 (AC5): the `.mlw` v1 weights container -- magic, version, a
//! UTF-8 JSON header naming the shape, little-endian `f32` parameters in
//! PyTorch `state_dict` order, and a trailing FNV-1a-64 checksum over
//! every preceding byte.
//!
//! `manta-decode` carries no JSON dependency (serde is its only one), so
//! the header parser here is a minimal reader for exactly the schema the
//! writer emits: a flat object of strings, numbers and one nested
//! string-valued object, in any order. `ml/cwn/export.py` (Phase 8)
//! writes the same schema, so a file trained off-repository loads.

use std::collections::BTreeMap;

/// The file magic.
pub const MLW_MAGIC: &[u8; 8] = b"MANTAMLW";
/// The only version this build reads.
pub const MLW_VERSION: u32 = 1;

/// The `.mlw` header: the model's shape and provenance, as the JSON
/// between the length word and the parameters.
#[derive(Debug, Clone, PartialEq)]
pub struct MlwHeader {
    /// The architecture tag; this build reads `"cwn-v1"` only.
    pub arch: String,
    /// Conv channel counts, MAN-620's CWN shape.
    pub c1: u32,
    pub c2: u32,
    /// The bidirectional GRU's hidden size per direction.
    pub hidden: u32,
    /// Output classes: 48 (blank, space, A-Z, 0-9, `/ ? = . ,`, the
    /// four prosigns, `<ERR>`).
    pub classes: u32,
    /// The feature layout version: 1, the five features of
    /// `crate::learned::features`.
    pub feature_version: u32,
    /// The CTC softmax temperature, fitted on `calib` (D5).
    pub temperature: f32,
    /// The 48 tokens, space-separated, index order.
    pub alphabet: String,
    /// Free-form provenance: generator, coppa pin, split seeds, training
    /// config hash, whatever the trainer wants named.
    pub provenance: BTreeMap<String, String>,
}

impl MlwHeader {
    /// The canonical JSON form, fixed field order, so the same header
    /// serializes to the same bytes every time.
    fn to_json(&self) -> String {
        let mut s = String::new();
        s.push('{');
        let mut first = true;
        let field = |s: &mut String, first: &mut bool, key: &str, val: &str| {
            if !*first {
                s.push(',');
            }
            *first = false;
            s.push_str(&escape(key));
            s.push(':');
            s.push_str(val);
        };
        field(&mut s, &mut first, "arch", &escape(&self.arch));
        field(&mut s, &mut first, "c1", &self.c1.to_string());
        field(&mut s, &mut first, "c2", &self.c2.to_string());
        field(&mut s, &mut first, "hidden", &self.hidden.to_string());
        field(&mut s, &mut first, "classes", &self.classes.to_string());
        field(
            &mut s,
            &mut first,
            "featureVersion",
            &self.feature_version.to_string(),
        );
        field(
            &mut s,
            &mut first,
            "temperature",
            &fmt_number(self.temperature),
        );
        field(&mut s, &mut first, "alphabet", &escape(&self.alphabet));
        if !self.provenance.is_empty() {
            if !first {
                s.push(',');
            }
            s.push_str("\"provenance\":{");
            let mut pf = true;
            for (k, v) in &self.provenance {
                if !pf {
                    s.push(',');
                }
                pf = false;
                s.push_str(&escape(k));
                s.push(':');
                s.push_str(&escape(v));
            }
            s.push('}');
        }
        s.push('}');
        s
    }
}

/// JSON string escaping for the header writer: the two mandatory
/// escapes plus the control range, enough for the ASCII-only values the
/// header carries.
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A JSON number in the plain decimal form the writer uses: enough
/// precision to round-trip an `f32` exactly.
fn fmt_number(v: f32) -> String {
    if v == v.trunc() && v.abs() < 1e15 {
        format!("{v:.1}")
    } else {
        let s = format!("{v}");
        // Rust's shortest round-trip form never needs an exponent for
        // the temperatures a header carries; keep it plain.
        s
    }
}

/// One parsed JSON value of the header schema.
#[derive(Debug, Clone, PartialEq)]
enum Json {
    Str(String),
    Num(f64),
    Obj(BTreeMap<String, Json>),
}

/// A byte cursor for the header parser.
struct P<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> P<'a> {
    /// Skips JSON's insignificant whitespace: space, tab, LF and CR.
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }
    fn eat(&mut self, c: u8) -> Result<(), String> {
        self.ws();
        if self.i >= self.b.len() || self.b[self.i] != c {
            return Err(format!(
                "malformed header: expected '{}' at byte {}",
                c as char, self.i
            ));
        }
        self.i += 1;
        Ok(())
    }
    fn ident(&mut self) -> Result<String, String> {
        self.ws();
        let start = self.i;
        while self.i < self.b.len()
            && (self.b[self.i].is_ascii_alphanumeric() || self.b[self.i] == b'_')
        {
            self.i += 1;
        }
        if self.i == start {
            return Err(format!("malformed header: no key at byte {}", start));
        }
        Ok(String::from_utf8_lossy(&self.b[start..self.i]).into_owned())
    }
    fn value(&mut self) -> Result<Json, String> {
        self.ws();
        if self.i >= self.b.len() {
            return Err("malformed header: truncated".into());
        }
        match self.b[self.i] {
            b'"' => Ok(Json::Str(self.string()?)),
            b'{' => {
                self.i += 1;
                let mut map = BTreeMap::new();
                self.ws();
                if self.i < self.b.len() && self.b[self.i] == b'}' {
                    self.i += 1;
                    return Ok(Json::Obj(map));
                }
                loop {
                    // A serializer may put whitespace after the `,`:
                    // skip it before choosing the quoted-key parser.
                    self.ws();
                    let key = if self.i < self.b.len() && self.b[self.i] == b'"' {
                        self.string()?
                    } else {
                        self.ident()?
                    };
                    self.eat(b':')?;
                    map.insert(key, self.value()?);
                    self.ws();
                    if self.i >= self.b.len() {
                        return Err("malformed header: truncated object".into());
                    }
                    match self.b[self.i] {
                        b',' => self.i += 1,
                        b'}' => {
                            self.i += 1;
                            break;
                        }
                        _ => {
                            return Err(format!(
                                "malformed header: expected ',' at byte {}",
                                self.i
                            ))
                        }
                    }
                }
                Ok(Json::Obj(map))
            }
            _ => {
                let start = self.i;
                while self.i < self.b.len()
                    && (self.b[self.i].is_ascii_digit()
                        || self.b[self.i] == b'-'
                        || self.b[self.i] == b'.'
                        || self.b[self.i] == b'+'
                        || self.b[self.i] == b'e'
                        || self.b[self.i] == b'E')
                {
                    self.i += 1;
                }
                if self.i == start {
                    return Err(format!("malformed header: bad value at byte {}", start));
                }
                let text = String::from_utf8_lossy(&self.b[start..self.i]);
                let num: f64 = text
                    .parse()
                    .map_err(|_| format!("malformed header: bad number `{text}`"))?;
                Ok(Json::Num(num))
            }
        }
    }
    fn string(&mut self) -> Result<String, String> {
        self.eat(b'"')?;
        let mut out = String::new();
        while self.i < self.b.len() {
            match self.b[self.i] {
                b'"' => {
                    self.i += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.i += 1;
                    if self.i >= self.b.len() {
                        return Err("malformed header: truncated escape".into());
                    }
                    match self.b[self.i] {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'n' => out.push('\n'),
                        b't' => out.push('\t'),
                        b'r' => out.push('\r'),
                        b'u' => {
                            if self.i + 4 >= self.b.len() {
                                return Err("malformed header: truncated \\u".into());
                            }
                            let hex = String::from_utf8_lossy(&self.b[self.i + 1..self.i + 5]);
                            let code = u32::from_str_radix(&hex, 16)
                                .map_err(|_| "malformed header: bad \\u".to_string())?;
                            out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                            self.i += 4;
                        }
                        _ => return Err("malformed header: bad escape".into()),
                    }
                    self.i += 1;
                }
                _ => {
                    // Copy the raw UTF-8 through: the header is ASCII
                    // except provenance notes, and the boundary walk
                    // below keeps multibyte sequences whole.
                    let start = self.i;
                    while self.i < self.b.len() && self.b[self.i] != b'"' && self.b[self.i] != b'\\'
                    {
                        self.i += 1;
                    }
                    out.push_str(&String::from_utf8_lossy(&self.b[start..self.i]));
                }
            }
        }
        Err("malformed header: unterminated string".into())
    }
}

fn number(v: &Json, key: &str) -> Result<f64, String> {
    match v {
        Json::Num(n) => Ok(*n),
        _ => Err(format!("malformed header: `{key}` is not a number")),
    }
}

fn uint(v: &Json, key: &str) -> Result<u32, String> {
    let n = number(v, key)?;
    if !(n >= 0.0 && n <= u32::MAX as f64 && n.fract() == 0.0) {
        return Err(format!("malformed header: `{key}` is not a u32"));
    }
    Ok(n as u32)
}

fn string(v: &Json, key: &str) -> Result<String, String> {
    match v {
        Json::Str(s) => Ok(s.clone()),
        _ => Err(format!("malformed header: `{key}` is not a string")),
    }
}

fn get<'a>(obj: &'a BTreeMap<String, Json>, key: &str) -> Result<&'a Json, String> {
    obj.get(key)
        .ok_or_else(|| format!("malformed header: `{key}` missing"))
}

/// The FNV-1a-64 checksum over `bytes`.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// The parameters, in `state_dict` order, that shape `(c1, c2, hidden)`
/// carries: `conv1.{weight,bias}`, `conv2.{weight,bias}`,
/// `gru.weight_ih_l0`/`weight_hh_l0`/`bias_ih_l0`/`bias_hh_l0` and the
/// same four with `_reverse`, then `head.{weight,bias}`.
pub fn param_count(c1: u32, c2: u32, hidden: u32) -> usize {
    let (c1, c2, h) = (c1 as usize, c2 as usize, hidden as usize);
    let conv1 = 5 * c1 * 5 + c1; // in-channels 5 (the features), kernel 5
    let conv2 = c2 * c1 * 5 + c2;
    let gru_dir = 3 * h * c2 + 3 * h * h + 2 * 3 * h;
    let head = 48 * 2 * h + 48;
    conv1 + conv2 + 2 * gru_dir + head
}

/// A parsed weights file.
#[derive(Debug, Clone, PartialEq)]
pub struct MlwWeights {
    pub header: MlwHeader,
    /// `state_dict` order, exactly [`param_count`] entries.
    pub params: Vec<f32>,
}

impl MlwWeights {
    /// Assembles weights, refusing a parameter count that does not
    /// match the header's shape.
    pub fn new(header: MlwHeader, params: Vec<f32>) -> Result<Self, String> {
        let want = param_count(header.c1, header.c2, header.hidden);
        if params.len() != want {
            return Err(format!(
                "parameter count {} does not match the header shape (expected {want})",
                params.len()
            ));
        }
        Ok(MlwWeights { header, params })
    }

    /// Serializes: magic, version, header length, the JSON header, the
    /// parameters, the trailing checksum.
    pub fn to_bytes(&self) -> Vec<u8> {
        let header = self.header.to_json();
        let n = self.params.len();
        let mut out = Vec::with_capacity(8 + 4 + 4 + header.len() + 4 * n + 8);
        out.extend_from_slice(MLW_MAGIC);
        out.extend_from_slice(&MLW_VERSION.to_le_bytes());
        out.extend_from_slice(&(header.len() as u32).to_le_bytes());
        out.extend_from_slice(header.as_bytes());
        for p in &self.params {
            out.extend_from_slice(&p.to_le_bytes());
        }
        out.extend_from_slice(&fnv1a64(&out).to_le_bytes());
        out
    }

    /// Parses and validates: magic, version, truncation, checksum, then
    /// the parameter count against the header shape.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < 8 + 4 + 4 + 8 {
            return Err("truncated: too short to be a weights file".into());
        }
        if &bytes[..8] != MLW_MAGIC {
            return Err("bad magic: not a manta weights file".into());
        }
        let version = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        if version != MLW_VERSION {
            return Err(format!(
                "unknown version {version} (this build reads version {MLW_VERSION})"
            ));
        }
        let hlen = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize;
        let body_end = 8 + 4 + 4 + hlen;
        if bytes.len() < body_end + 8 {
            return Err("truncated: the file ends inside the header".into());
        }
        let header_bytes = &bytes[16..body_end];
        let header = parse_header(header_bytes)?;
        let n = param_count(header.c1, header.c2, header.hidden);
        let params_end = body_end + 4 * n;
        if bytes.len() < params_end + 8 {
            return Err("truncated: the file ends inside the parameters".into());
        }
        if bytes.len() != params_end + 8 {
            return Err(
                "truncated or overlong: the parameter block disagrees with the header".into(),
            );
        }
        let checksum = u64::from_le_bytes(
            bytes[params_end..params_end + 8]
                .try_into()
                .expect("eight bytes"),
        );
        if checksum != fnv1a64(&bytes[..params_end]) {
            return Err(
                "checksum mismatch (the file is damaged or is not a manta weights file)".into(),
            );
        }
        let mut params = Vec::with_capacity(n);
        for i in 0..n {
            let off = body_end + 4 * i;
            params.push(f32::from_le_bytes(
                bytes[off..off + 4].try_into().expect("four bytes"),
            ));
        }
        Ok(MlwWeights { header, params })
    }
}

/// Parses the header JSON into an [`MlwHeader`].
fn parse_header(b: &[u8]) -> Result<MlwHeader, String> {
    let mut p = P { b, i: 0 };
    let root = p.value()?;
    let Json::Obj(obj) = root else {
        return Err("malformed header: the root is not an object".into());
    };
    let arch = string(get(&obj, "arch")?, "arch")?;
    if arch != "cwn-v1" {
        return Err(format!("unknown arch `{arch}` (this build reads cwn-v1)"));
    }
    let c1 = uint(get(&obj, "c1")?, "c1")?;
    let c2 = uint(get(&obj, "c2")?, "c2")?;
    let hidden = uint(get(&obj, "hidden")?, "hidden")?;
    let classes = uint(get(&obj, "classes")?, "classes")?;
    let feature_version = uint(get(&obj, "featureVersion")?, "featureVersion")?;
    let temperature = number(get(&obj, "temperature")?, "temperature")? as f32;
    let alphabet = string(get(&obj, "alphabet")?, "alphabet")?;
    let provenance = match obj.get("provenance") {
        None => BTreeMap::new(),
        Some(Json::Obj(map)) => {
            let mut out = BTreeMap::new();
            for (k, v) in map {
                out.insert(k.clone(), string(v, k)?);
            }
            out
        }
        Some(_) => return Err("malformed header: `provenance` is not an object".into()),
    };
    if classes != crate::learned::CLASSES as u32 {
        return Err(format!(
            "class count {classes} (this build reads {})",
            crate::learned::CLASSES
        ));
    }
    if feature_version != crate::learned::FEATURE_VERSION {
        return Err(format!(
            "feature version {feature_version} (this build reads {})",
            crate::learned::FEATURE_VERSION
        ));
    }
    Ok(MlwHeader {
        arch,
        c1,
        c2,
        hidden,
        classes,
        feature_version,
        temperature,
        alphabet,
        provenance,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::learned::ALPHABET;

    /// A small but real header, with provenance, for the round trip.
    fn header() -> MlwHeader {
        let mut provenance = BTreeMap::new();
        provenance.insert("generator".to_string(), "test".to_string());
        MlwHeader {
            arch: "cwn-v1".into(),
            c1: 4,
            c2: 6,
            hidden: 5,
            classes: crate::learned::CLASSES as u32,
            feature_version: crate::learned::FEATURE_VERSION,
            temperature: 0.75,
            alphabet: ALPHABET.join(" "),
            provenance,
        }
    }

    /// AC5: a `.mlw` v1 file round-trips byte for byte.
    #[test]
    fn weights_round_trip() {
        let n = param_count(4, 6, 5);
        let params: Vec<f32> = (0..n).map(|i| (i as f32) / 100.0 - 0.5).collect();
        let w = MlwWeights::new(header(), params).unwrap();
        let bytes = w.to_bytes();
        let back = MlwWeights::from_bytes(&bytes).unwrap();
        assert_eq!(back, w);
        assert_eq!(back.to_bytes(), bytes);
    }

    /// AC5: a bad magic is refused.
    #[test]
    fn loader_rejects_bad_magic() {
        let w = MlwWeights::new(header(), vec![0.0; param_count(4, 6, 5)]).unwrap();
        let mut bytes = w.to_bytes();
        bytes[0] = b'X';
        let err = MlwWeights::from_bytes(&bytes).unwrap_err();
        assert!(err.contains("bad magic"), "{err}");
    }

    /// AC5: an unknown version is refused, naming it.
    #[test]
    fn loader_rejects_unknown_version() {
        let w = MlwWeights::new(header(), vec![0.0; param_count(4, 6, 5)]).unwrap();
        let mut bytes = w.to_bytes();
        bytes[8..12].copy_from_slice(&2u32.to_le_bytes());
        let err = MlwWeights::from_bytes(&bytes).unwrap_err();
        assert!(err.contains("unknown version 2"), "{err}");
    }

    /// AC5: a truncated payload is refused, wherever the cut lands.
    #[test]
    fn loader_rejects_truncation() {
        let w = MlwWeights::new(header(), vec![0.0; param_count(4, 6, 5)]).unwrap();
        let bytes = w.to_bytes();
        for cut in [4, 12, 16, 20, bytes.len() - 8, bytes.len() - 1] {
            let err = MlwWeights::from_bytes(&bytes[..cut]).unwrap_err();
            assert!(err.contains("truncated"), "cut {cut}: {err}");
        }
    }

    /// AC5: an FNV-1a-64 checksum mismatch is refused.
    #[test]
    fn loader_rejects_checksum_mismatch() {
        let w = MlwWeights::new(header(), vec![0.0; param_count(4, 6, 5)]).unwrap();
        let mut bytes = w.to_bytes();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        let err = MlwWeights::from_bytes(&bytes).unwrap_err();
        assert!(
            err.contains("checksum mismatch (the file is damaged or is not a manta weights file)"),
            "{err}"
        );
    }

    /// AC5: a parameter count that disagrees with the header's shape is
    /// refused, by the constructor and by the loader.
    #[test]
    fn loader_rejects_shape_mismatch() {
        let err = MlwWeights::new(header(), vec![0.0; 10]).unwrap_err();
        assert!(
            err.contains("parameter count 10 does not match the header shape"),
            "{err}"
        );
        // A file whose header claims a shape its parameter block does not
        // fill: shrink the block, rebuild the checksum so only the shape
        // is wrong.
        let w = MlwWeights::new(header(), vec![0.0; param_count(4, 6, 5)]).unwrap();
        let bytes = w.to_bytes();
        let keep = bytes.len() - 8 - 4;
        let mut short: Vec<u8> = bytes[..keep].to_vec();
        short.extend_from_slice(&fnv1a64(&short).to_le_bytes());
        let err = MlwWeights::from_bytes(&short).unwrap_err();
        assert!(
            err.contains("truncated: the file ends inside the parameters"),
            "{err}"
        );
    }

    /// Frames `json` as a `.mlw` v1 file around `n` zero parameters,
    /// with a valid length word and checksum.
    fn file_with_header(json: &str, n: usize) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MLW_MAGIC);
        out.extend_from_slice(&MLW_VERSION.to_le_bytes());
        out.extend_from_slice(&(json.len() as u32).to_le_bytes());
        out.extend_from_slice(json.as_bytes());
        for _ in 0..n {
            out.extend_from_slice(&0f32.to_le_bytes());
        }
        let sum = fnv1a64(&out);
        out.extend_from_slice(&sum.to_le_bytes());
        out
    }

    /// A header written by an ordinary JSON serializer, with whitespace
    /// (space, tab, CR, LF) after every `,` and `:`, loads to the same
    /// header as the compact form.
    #[test]
    fn loader_accepts_whitespace_between_header_tokens() {
        let h = header();
        let spaced = format!(
            "{{\r\n\t\"arch\": \"cwn-v1\", \"c1\": {}, \"c2\": {},\n \"hidden\": {}, \
             \"classes\": {}, \"featureVersion\": {}, \"temperature\": 0.75, \
             \"alphabet\": {}, \"provenance\": {{ \"generator\": \"test\" }}\r\n}}",
            h.c1,
            h.c2,
            h.hidden,
            h.classes,
            h.feature_version,
            escape(&h.alphabet),
        );
        let bytes = file_with_header(&spaced, param_count(h.c1, h.c2, h.hidden));
        let back = MlwWeights::from_bytes(&bytes).unwrap();
        assert_eq!(back.header, h);
    }

    /// FNV-1a-64 against the published test vectors.
    #[test]
    fn fnv_matches_the_reference_vectors() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x85944171f73967e8);
    }
}
