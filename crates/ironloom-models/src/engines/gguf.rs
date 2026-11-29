//! Bounded single-file GGUF metadata inspection, without tensor reads or capability inference.
use crate::providers::AdapterError;
use std::{
    collections::BTreeSet,
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};
const MAGIC: [u8; 4] = *b"GGUF";
const MAX_METADATA_BYTES: u64 = 256 * 1024 * 1024;
const MAX_KEYS: u64 = 65536;
const MAX_KEY_BYTES: u64 = 4096;
const MAX_ARRAY_ELEMENTS: u64 = 10_000_000;
const STRING: u32 = 8;
const ARRAY: u32 = 9;
const DEFAULT_TEMPLATE: &[u8] = b"tokenizer.chat_template";
const NAMED_TEMPLATE_PREFIX: &[u8] = b"tokenizer.chat_template.";
const TEMPLATE_NAMES: &[u8] = b"tokenizer.chat_templates";
const TOOL_USE: &str = "tool_use";

/// Literal UTF-8 source metadata only; neither presence nor content establishes formatting support.
#[derive(Debug, Default, Eq, PartialEq)]
pub(super) struct TemplateSources {
    /// Exact default source; absent is distinct from a present empty string.
    pub(super) default: Option<String>,
    /// Exact tool_use source; no fallback from another named variant.
    pub(super) tool_use: Option<String>,
}
struct Metadata {
    reader: File,
    limit: u64,
}
impl Metadata {
    fn bytes<const N: usize>(&mut self) -> Result<[u8; N], AdapterError> {
        if self
            .reader
            .stream_position()
            .map_err(|_| AdapterError::Unavailable)?
            .checked_add(N as u64)
            .is_none_or(|end| end > self.limit)
        {
            return Err(AdapterError::Unsupported);
        }
        let mut value = [0; N];
        self.reader
            .read_exact(&mut value)
            .map_err(|_| AdapterError::Unsupported)?;
        Ok(value)
    }
    fn blob(&mut self, length: u64) -> Result<Vec<u8>, AdapterError> {
        if self
            .reader
            .stream_position()
            .map_err(|_| AdapterError::Unavailable)?
            .checked_add(length)
            .is_none_or(|end| end > self.limit)
        {
            return Err(AdapterError::Unsupported);
        }
        let mut bytes = vec![0; usize::try_from(length).map_err(|_| AdapterError::Unsupported)?];
        self.reader
            .read_exact(&mut bytes)
            .map_err(|_| AdapterError::Unsupported)?;
        Ok(bytes)
    }
    fn string(&mut self) -> Result<String, AdapterError> {
        let length = self.u64()?;
        let text = String::from_utf8(self.blob(length)?).map_err(|_| AdapterError::Unsupported)?;
        // The pinned C++ lookup passes c_str(); accepting NUL would hash bytes it cannot use.
        if text.contains('\0') {
            return Err(AdapterError::Unsupported);
        }
        Ok(text)
    }
    fn variant_names(&mut self) -> Result<BTreeSet<String>, AdapterError> {
        if self.u32()? != STRING {
            return Err(AdapterError::Unsupported);
        }
        let count = self.u64()?;
        // Each name needs its own metadata key, already bounded by MAX_KEYS.
        if count > MAX_ARRAY_ELEMENTS || count > MAX_KEYS {
            return Err(AdapterError::Unsupported);
        }
        let mut names = BTreeSet::new();
        for _ in 0..count {
            let name = self.string()?;
            if name.is_empty() || !names.insert(name) {
                return Err(AdapterError::Unsupported);
            }
        }
        Ok(names)
    }
    fn u32(&mut self) -> Result<u32, AdapterError> {
        Ok(u32::from_le_bytes(self.bytes()?))
    }
    fn u64(&mut self) -> Result<u64, AdapterError> {
        Ok(u64::from_le_bytes(self.bytes()?))
    }
    fn skip(&mut self, count: u64) -> Result<(), AdapterError> {
        if self
            .reader
            .stream_position()
            .map_err(|_| AdapterError::Unavailable)?
            .checked_add(count)
            .is_none_or(|end| end > self.limit)
        {
            return Err(AdapterError::Unsupported);
        }
        self.reader
            .seek(SeekFrom::Current(
                i64::try_from(count).map_err(|_| AdapterError::Unsupported)?,
            ))
            .map_err(|_| AdapterError::Unavailable)?;
        Ok(())
    }
    fn value(&mut self, kind: u32) -> Result<Option<u64>, AdapterError> {
        match kind {
            0 => Ok(Some(u64::from(self.bytes::<1>()?[0]))),
            2 => Ok(Some(u64::from(u16::from_le_bytes(self.bytes()?)))),
            4 => Ok(Some(u64::from(self.u32()?))),
            10 => Ok(Some(self.u64()?)),
            1 | 7 => {
                self.skip(1)?;
                Ok(None)
            }
            3 => {
                self.skip(2)?;
                Ok(None)
            }
            5 | 6 => {
                self.skip(4)?;
                Ok(None)
            }
            11 | 12 => {
                self.skip(8)?;
                Ok(None)
            }
            8 => {
                let length = self.u64()?;
                self.skip(length)?;
                Ok(None)
            }
            9 => {
                let element = self.u32()?;
                let count = self.u64()?;
                if count > MAX_ARRAY_ELEMENTS {
                    return Err(AdapterError::Unsupported);
                }
                let width = match element {
                    0 | 1 | 7 => Some(1u64),
                    2 | 3 => Some(2),
                    4..=6 => Some(4),
                    10..=12 => Some(8),
                    8 => None,
                    _ => return Err(AdapterError::Unsupported),
                };
                if let Some(width) = width {
                    self.skip(count.checked_mul(width).ok_or(AdapterError::Unsupported)?)?;
                } else {
                    for _ in 0..count {
                        let length = self.u64()?;
                        self.skip(length)?;
                    }
                }
                Ok(None)
            }
            _ => Err(AdapterError::Unsupported),
        }
    }
}
/// Rejects implicit sibling shards before spawning any helper. Initial support is little-endian
/// GGUF v2/v3; unknown/malformed metadata never permits a load or claims hardware qualification.
pub(super) fn single_file(path: &Path) -> Result<(), AdapterError> {
    template_sources(path).map(|_| ())
}
/// Extracts only literal default/tool_use sources from bounded single-shard GGUF v2/v3 metadata.
/// Missing keys remain absent. Malformed, unsupported or ambiguous representations are rejected.
/// The caller must supply an owning verified file; this parser neither verifies inventory nor
/// applies model-name fallbacks, template rewrites, rendering or capability analysis.
pub(super) fn template_sources(path: &Path) -> Result<TemplateSources, AdapterError> {
    let file = File::open(path).map_err(|_| AdapterError::Unavailable)?;
    let limit = file
        .metadata()
        .map_err(|_| AdapterError::Unavailable)?
        .len()
        .min(MAX_METADATA_BYTES);
    let mut metadata = Metadata {
        reader: file,
        limit,
    };
    if metadata.bytes::<4>()? != MAGIC || !matches!(metadata.u32()?, 2 | 3) {
        return Err(AdapterError::Unsupported);
    }
    let _tensors = metadata.u64()?;
    let keys = metadata.u64()?;
    if keys > MAX_KEYS {
        return Err(AdapterError::Unsupported);
    }
    let mut sources = TemplateSources::default();
    let mut names = None;
    let mut named_sources = BTreeSet::new();
    let mut count_seen = false;
    let mut number_seen = false;
    for _ in 0..keys {
        let length = metadata.u64()?;
        if length > MAX_KEY_BYTES {
            return Err(AdapterError::Unsupported);
        }
        let key = metadata.blob(length)?;
        let kind = metadata.u32()?;
        if key == DEFAULT_TEMPLATE {
            if kind != STRING || sources.default.is_some() {
                return Err(AdapterError::Unsupported);
            }
            sources.default = Some(metadata.string()?);
            continue;
        }
        if key == TEMPLATE_NAMES {
            if kind != ARRAY || names.is_some() {
                return Err(AdapterError::Unsupported);
            }
            names = Some(metadata.variant_names()?);
            continue;
        }
        if let Some(name) = key.strip_prefix(NAMED_TEMPLATE_PREFIX) {
            let name = std::str::from_utf8(name).map_err(|_| AdapterError::Unsupported)?;
            if kind != STRING
                || name.is_empty()
                || name.contains('\0')
                || !named_sources.insert(name.to_owned())
            {
                return Err(AdapterError::Unsupported);
            }
            if name == TOOL_USE {
                sources.tool_use = Some(metadata.string()?);
            } else {
                metadata.string()?;
            }
            continue;
        }
        let value = metadata.value(kind)?;
        match key.as_slice() {
            b"split.count" => {
                if count_seen || value != Some(1) {
                    return Err(AdapterError::Unsupported);
                }
                count_seen = true;
            }
            b"split.no" => {
                if number_seen || value != Some(0) {
                    return Err(AdapterError::Unsupported);
                }
                number_seen = true;
            }
            _ => {}
        }
    }
    if names.is_some_and(|names| !names.is_subset(&named_sources)) {
        return Err(AdapterError::Unsupported);
    }
    Ok(sources)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn string(bytes: &[u8]) -> Vec<u8> {
        let mut out = (bytes.len() as u64).to_le_bytes().to_vec();
        out.extend_from_slice(bytes);
        out
    }
    fn entry(key: &[u8], kind: u32, value: &[u8]) -> Vec<u8> {
        let mut out = string(key);
        out.extend(kind.to_le_bytes());
        out.extend(value);
        out
    }
    fn names(values: &[&[u8]]) -> Vec<u8> {
        let mut out = STRING.to_le_bytes().to_vec();
        out.extend((values.len() as u64).to_le_bytes());
        for value in values {
            out.extend(string(value));
        }
        out
    }
    fn file(entries: Vec<Vec<u8>>, version: u32) -> tempfile::NamedTempFile {
        use std::io::Write;
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&MAGIC).unwrap();
        file.write_all(&version.to_le_bytes()).unwrap();
        // No tensor descriptor or tensor payload is supplied or interpreted.
        file.write_all(&u64::MAX.to_le_bytes()).unwrap();
        file.write_all(&(entries.len() as u64).to_le_bytes())
            .unwrap();
        for entry in entries {
            file.write_all(&entry).unwrap();
        }
        file
    }
    fn source(key: &[u8], text: &[u8]) -> Vec<u8> {
        entry(key, STRING, &string(text))
    }
    fn rejected(entries: Vec<Vec<u8>>) {
        let file = file(entries, 3);
        assert!(matches!(
            template_sources(file.path()),
            Err(AdapterError::Unsupported)
        ));
        assert!(matches!(
            single_file(file.path()),
            Err(AdapterError::Unsupported)
        ));
    }

    #[test]
    fn exact_default_and_tool_use_bytes_survive_both_supported_versions() {
        let default = "  {{ messages }}\r\n\t café 🧵 ";
        let tool_use = "{% if tools %}\n{{ tools }}\n{% endif %}\n";
        for version in [2, 3] {
            // Variant declarations may precede their sources. No dictionary value encoding.
            let file = file(
                vec![
                    entry(TEMPLATE_NAMES, ARRAY, &names(&[b"tool_use", b"other"])),
                    source(DEFAULT_TEMPLATE, default.as_bytes()),
                    source(b"tokenizer.chat_template.other", b"not selected"),
                    source(b"tokenizer.chat_template.tool_use", tool_use.as_bytes()),
                ],
                version,
            );
            let sources = template_sources(file.path()).unwrap();
            assert_eq!(
                sources.default.as_deref().unwrap().as_bytes(),
                default.as_bytes()
            );
            assert_eq!(
                sources.tool_use.as_deref().unwrap().as_bytes(),
                tool_use.as_bytes()
            );
            single_file(file.path()).unwrap();
        }
    }

    #[test]
    fn missing_empty_and_unlisted_named_sources_are_distinct_without_fallback() {
        let missing = file(vec![], 3);
        assert_eq!(
            template_sources(missing.path()).unwrap(),
            TemplateSources::default()
        );
        let empty = file(vec![source(DEFAULT_TEMPLATE, b"")], 3);
        assert_eq!(
            template_sources(empty.path()).unwrap().default,
            Some(String::new())
        );
        let only_tools = file(
            vec![source(b"tokenizer.chat_template.tool_use", b"exact tools")],
            3,
        );
        let sources = template_sources(only_tools.path()).unwrap();
        assert!(sources.default.is_none());
        assert_eq!(sources.tool_use.as_deref(), Some("exact tools"));
        let named_default = file(
            vec![source(
                b"tokenizer.chat_template.default",
                b"not the default key",
            )],
            3,
        );
        assert_eq!(
            template_sources(named_default.path()).unwrap(),
            TemplateSources::default()
        );
    }

    #[test]
    fn duplicate_or_inconsistent_variant_metadata_is_never_accepted() {
        for key in [DEFAULT_TEMPLATE, b"tokenizer.chat_template.tool_use"] {
            rejected(vec![source(key, b"one"), source(key, b"two")]);
        }
        rejected(vec![
            entry(TEMPLATE_NAMES, ARRAY, &names(&[])),
            entry(TEMPLATE_NAMES, ARRAY, &names(&[])),
        ]);
        rejected(vec![entry(
            TEMPLATE_NAMES,
            ARRAY,
            &names(&[b"tool_use", b"tool_use"]),
        )]);
        rejected(vec![entry(TEMPLATE_NAMES, ARRAY, &names(&[b""]))]);
        rejected(vec![entry(TEMPLATE_NAMES, ARRAY, &names(&[b"tool_use"]))]);
        rejected(vec![
            entry(TEMPLATE_NAMES, ARRAY, &names(&[b"other"])),
            source(b"tokenizer.chat_template.tool_use", b"not other"),
        ]);
    }

    #[test]
    fn malformed_types_strings_lengths_and_declarations_fail_closed() {
        for key in [DEFAULT_TEMPLATE, b"tokenizer.chat_template.tool_use"] {
            rejected(vec![entry(key, 4, &1u32.to_le_bytes())]);
            rejected(vec![source(key, &[0xff])]);
            rejected(vec![source(key, b"prefix\0hidden")]);
            rejected(vec![entry(key, STRING, &20u64.to_le_bytes())]);
            rejected(vec![entry(key, STRING, &u64::MAX.to_le_bytes())]);
        }
        rejected(vec![entry(TEMPLATE_NAMES, STRING, &string(b"tool_use"))]);
        let mut wrong_element = 4u32.to_le_bytes().to_vec();
        wrong_element.extend(1u64.to_le_bytes());
        wrong_element.extend(1u32.to_le_bytes());
        rejected(vec![entry(TEMPLATE_NAMES, ARRAY, &wrong_element)]);
        rejected(vec![entry(TEMPLATE_NAMES, ARRAY, &names(&[b"tool\0use"]))]);
        rejected(vec![entry(TEMPLATE_NAMES, ARRAY, &names(&[&[0xff]]))]);
        let mut oversized = STRING.to_le_bytes().to_vec();
        oversized.extend((MAX_ARRAY_ELEMENTS + 1).to_le_bytes());
        rejected(vec![entry(TEMPLATE_NAMES, ARRAY, &oversized)]);
    }

    #[test]
    fn existing_shard_header_and_metadata_limits_remain_enforced() {
        rejected(vec![entry(b"split.count", 4, &2u32.to_le_bytes())]);
        rejected(vec![entry(b"split.no", 4, &1u32.to_le_bytes())]);
        let unknown = file(vec![], 1);
        assert!(template_sources(unknown.path()).is_err());
        let valid = file(
            vec![
                entry(b"split.count", 4, &1u32.to_le_bytes()),
                entry(b"split.no", 4, &0u32.to_le_bytes()),
            ],
            3,
        );
        assert_eq!(
            template_sources(valid.path()).unwrap(),
            TemplateSources::default()
        );
        let oversized_key = file(vec![], 3);
        use std::io::Write;
        let mut writer = oversized_key.reopen().unwrap();
        writer.seek(SeekFrom::Start(16)).unwrap();
        writer.write_all(&1u64.to_le_bytes()).unwrap();
        writer
            .write_all(&(MAX_KEY_BYTES + 1).to_le_bytes())
            .unwrap();
        assert!(template_sources(oversized_key.path()).is_err());
        let oversized_source = file(
            vec![entry(
                DEFAULT_TEMPLATE,
                STRING,
                &MAX_METADATA_BYTES.to_le_bytes(),
            )],
            3,
        );
        oversized_source
            .as_file()
            .set_len(MAX_METADATA_BYTES + 1)
            .unwrap();
        assert!(template_sources(oversized_source.path()).is_err());
    }
}
