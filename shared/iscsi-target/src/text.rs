//! iSCSI's text: `key=value` pairs, each ended by a zero byte, in login and text units.

/// The pairs in `data`, in order. A pair with no `=` is dropped.
pub fn parse(data: &[u8]) -> Vec<(String, String)> {
    data.split(|&byte| byte == 0)
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| {
            let pair = String::from_utf8_lossy(pair);
            let (key, value) = pair.split_once('=')?;
            Some((key.to_owned(), value.to_owned()))
        })
        .collect()
}

/// `pairs` as a data segment.
pub fn encode(pairs: &[(String, String)]) -> Vec<u8> {
    let mut data = Vec::new();
    for (key, value) in pairs {
        data.extend(key.as_bytes());
        data.push(b'=');
        data.extend(value.as_bytes());
        data.push(0);
    }
    data
}

/// The value of `key` in `pairs`.
pub fn get<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs.iter().find(|(name, _)| name == key).map(|(_, value)| value.as_str())
}

/// Bytes written as CHAP writes them: `0x` and hexadecimal digits.
pub fn hex(bytes: &[u8]) -> String {
    let digits: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("0x{digits}")
}

/// The bytes in a CHAP value: `0x` and hexadecimal digits, or `0b` and base64.
pub fn binary(value: &str) -> Option<Vec<u8>> {
    if let Some(digits) = value.strip_prefix("0x").or_else(|| value.strip_prefix("0X")) {
        let digits = if digits.len() % 2 == 1 { format!("0{digits}") } else { digits.to_owned() };
        return (0..digits.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&digits[at..at + 2], 16).ok())
            .collect();
    }
    let text = value.strip_prefix("0b").or_else(|| value.strip_prefix("0B"))?;
    base64(text)
}

fn base64(text: &str) -> Option<Vec<u8>> {
    let mut bits = 0u32;
    let mut held = 0;
    let mut out = Vec::new();
    for byte in text.bytes().filter(|&byte| byte != b'=') {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = (bits << 6) | value as u32;
        held += 6;
        if held >= 8 {
            held -= 8;
            out.push((bits >> held) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_go_both_ways() {
        let pairs =
            vec![("InitiatorName".to_owned(), "iqn.x:y".to_owned()), ("A".to_owned(), "b=c".to_owned())];
        let data = encode(&pairs);
        assert_eq!(data, b"InitiatorName=iqn.x:y\0A=b=c\0");
        assert_eq!(parse(&data), pairs);
        assert_eq!(get(&pairs, "A"), Some("b=c"));
        assert_eq!(parse(b"NoValue\0K=v\0\0"), vec![("K".to_owned(), "v".to_owned())]);
    }

    #[test]
    fn chap_values_are_read_in_either_form() {
        assert_eq!(hex(&[0, 0xAB, 0x10]), "0x00ab10");
        assert_eq!(binary("0x00ab10"), Some(vec![0, 0xAB, 0x10]));
        assert_eq!(binary("0xabc"), Some(vec![0x0A, 0xBC]));
        assert_eq!(binary("0bAKsQ"), Some(vec![0, 0xAB, 0x10]));
        assert_eq!(binary("0bAKsQ=="), Some(vec![0, 0xAB, 0x10]));
        assert_eq!(binary("abc"), None);
        assert_eq!(binary("0xzz"), None);
    }
}
