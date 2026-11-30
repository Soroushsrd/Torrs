const MAX_DEPTH: usize = 64;

/// Returns the length of the first complete bencoded value in `data`.
pub fn value_len(data: &[u8]) -> Option<usize> {
    skip_value(data, 0, 0)
}

/// Returns the raw encoded bytes of `key`'s value in the top-level dictionary `data`.
pub fn dict_value<'a>(data: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    if *data.first()? != b'd' {
        return None;
    }
    let mut pos = 1;
    while *data.get(pos)? != b'e' {
        let (current_key, value_start) = byte_string(data, pos)?;
        let value_end = skip_value(data, value_start, 1)?;
        if current_key == key {
            return Some(&data[value_start..value_end]);
        }
        pos = value_end;
    }
    None
}

fn byte_string(data: &[u8], pos: usize) -> Option<(&[u8], usize)> {
    let colon = pos + data.get(pos..)?.iter().position(|&b| b == b':')?;
    let len: usize = std::str::from_utf8(&data[pos..colon]).ok()?.parse().ok()?;
    let start = colon + 1;
    let end = start.checked_add(len)?;
    Some((data.get(start..end)?, end))
}

fn skip_value(data: &[u8], pos: usize, depth: usize) -> Option<usize> {
    if depth > MAX_DEPTH {
        return None;
    }
    match *data.get(pos)? {
        b'i' => Some(pos + data[pos..].iter().position(|&b| b == b'e')? + 1),
        b'l' | b'd' => {
            let mut next = pos + 1;
            while *data.get(next)? != b'e' {
                next = skip_value(data, next, depth + 1)?;
            }
            Some(next + 1)
        }
        b'0'..=b'9' => byte_string(data, pos).map(|(_, end)| end),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_scalar_values() {
        assert_eq!(value_len(b"i42etrailing"), Some(4));
        assert_eq!(value_len(b"4:spamtrailing"), Some(6));
        assert_eq!(value_len(b"0:"), Some(2));
    }

    #[test]
    fn measures_nested_containers() {
        assert_eq!(value_len(b"d3:keyl1:ai1eee"), Some(15));
        assert_eq!(value_len(b"lde"), None);
        assert_eq!(value_len(b"ldee"), Some(4));
    }

    #[test]
    fn rejects_truncated_or_malformed_input() {
        assert_eq!(value_len(b""), None);
        assert_eq!(value_len(b"5:spam"), None);
        assert_eq!(value_len(b"i42"), None);
        assert_eq!(value_len(b"d3:key"), None);
        assert_eq!(value_len(b"x"), None);
        assert_eq!(value_len(b"99999999999999999999999:a"), None);
    }

    #[test]
    fn rejects_excessive_nesting() {
        let deep = format!("{}{}", "l".repeat(MAX_DEPTH + 2), "e".repeat(MAX_DEPTH + 2));
        assert_eq!(value_len(deep.as_bytes()), None);
    }

    #[test]
    fn finds_raw_dict_values_without_reencoding() {
        let data = b"d1:ai1e4:infod1:zi1e1:ai2ee1:ci3ee";
        assert_eq!(dict_value(data, b"info"), Some(&b"d1:zi1e1:ai2ee"[..]));
        assert_eq!(dict_value(data, b"c"), Some(&b"i3e"[..]));
        assert_eq!(dict_value(data, b"missing"), None);
        assert_eq!(dict_value(b"li1ee", b"a"), None);
    }
}
