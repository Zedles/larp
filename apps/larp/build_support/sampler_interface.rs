//! Emit the fallback binding interface for replacements whose static sampler
//! descriptors are recorded beside their HLSL declarations.

use std::fmt::Write as _;
use std::io;
use std::path::Path;

const OPT_IN: &str = "// larp: generate sampler interface";
const HEADER: &str = "# Generated from the replacement's HLSL sampler declarations.\n";

fn from_source(source: &str) -> Result<Option<String>, String> {
    if !source.lines().any(|line| line.trim() == OPT_IN) {
        return Ok(None);
    }
    let mut samplers = Vec::new();
    for (line_index, line) in source.lines().enumerate() {
        let line = line.trim();
        let kind = line.split_ascii_whitespace().next();
        if !matches!(kind, Some("SamplerState" | "SamplerComparisonState")) {
            continue;
        }
        let bad = || {
            format!(
                "line {}: expected an s-register in space0 and four sampler words",
                line_index + 1
            )
        };
        let (declaration, words) = line.split_once("//").ok_or_else(bad)?;
        let (_, binding) = declaration.split_once(": register(s").ok_or_else(bad)?;
        let slot = binding
            .trim_end()
            .strip_suffix(", space0);")
            .and_then(|slot| slot.parse::<usize>().ok())
            .ok_or_else(bad)?;
        let words = words
            .split(',')
            .map(|word| {
                let word = word.trim();
                u32::from_str_radix(word.strip_prefix("0x").unwrap_or(word), 16)
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| bad())?;
        let [a, b, c, d] = words.try_into().map_err(|_| bad())?;
        samplers.push((slot, [a, b, c, d], kind == Some("SamplerComparisonState")));
    }
    if samplers.is_empty() {
        return Err("no static sampler declarations found".into());
    }
    samplers.sort_unstable_by_key(|&(slot, _, _)| slot);
    let mut output = HEADER.to_owned();
    for (expected, (slot, [a, b, c, d], compare)) in samplers.into_iter().enumerate() {
        if slot != expected {
            return Err(format!(
                "static sampler registers must be consecutive and unique: expected s{expected}, got s{slot}"
            ));
        }
        let suffix = if compare { " compare" } else { "" };
        writeln!(
            output,
            "sampler {slot} {a:08x} {b:08x} {c:08x} {d:08x}{suffix}"
        )
        .unwrap();
    }
    Ok(Some(output))
}

pub fn update(source_path: &Path, source: &str, out_path: &Path) -> Result<(), String> {
    let interface = from_source(source)?;
    if source_path.with_extension("interface").is_file() {
        if interface.is_some() {
            return Err("both a handwritten and a generated .interface were requested".into());
        }
        return Ok(());
    }
    let old = match std::fs::read_to_string(out_path) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.to_string()),
    };
    if let Some(interface) = interface {
        if old.as_ref() == Some(&interface) {
            return Ok(());
        }
        let part = out_path.with_extension("interface.part");
        std::fs::write(&part, interface)
            .and_then(|()| std::fs::rename(&part, out_path))
            .map_err(|e| e.to_string())
    } else if old.is_some_and(|text| text.starts_with(HEADER)) {
        std::fs::remove_file(out_path).map_err(|e| e.to_string())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interface_follows_register_order_and_sampler_type() {
        let source = format!(
            "{OPT_IN}\nSamplerComparisonState cmp : register(s1, space0); // 0x3092, 0x00c00000, 0x18500000, 0\n\
             SamplerState regular : register(s0, space0); // 0x92, 0x00c00000, 0x14000000, 0"
        );
        assert_eq!(
            from_source(&source).unwrap().unwrap(),
            format!(
                "{HEADER}sampler 0 00000092 00c00000 14000000 00000000\nsampler 1 00003092 00c00000 18500000 00000000 compare\n"
            )
        );
    }

    #[test]
    fn refuses_incomplete_or_ambiguous_bindings() {
        for declarations in [
            "SamplerState first : register(s0, space0); // 0, 0, 0",
            "SamplerState first : register(s0, space1); // 0, 0, 0, 0",
            "SamplerState first : register(s1, space0); // 0, 0, 0, 0",
            "SamplerState first : register(s0, space0); // 0, 0, 0, 0\nSamplerState second : register(s0, space0); // 0, 0, 0, 0",
        ] {
            assert!(
                from_source(&format!("{OPT_IN}\n{declarations}")).is_err(),
                "{declarations}"
            );
        }
        assert_eq!(
            from_source("SamplerState dynamic_sampler : register(s1, space0);").unwrap(),
            None
        );
    }
}
