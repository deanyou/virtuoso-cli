//! Read newest records first, returning matches in chronological order.
use std::io::{self, Read, Seek, SeekFrom};

const BLOCK: usize = 16 * 1024;

/// Memory is proportional to the longest visited record plus the selected output.
/// Decode only complete lines, even when a block splits a UTF-8 character.
pub(crate) fn matching<T>(
    mut input: impl Read + Seek,
    limit: usize,
    mut select: impl FnMut(&str) -> Option<T>,
) -> io::Result<Vec<T>> {
    let mut result = Vec::new();
    if limit == 0 {
        return Ok(result);
    }
    let end = input.seek(SeekFrom::End(0))?;
    let mut pos = end;
    let mut buf = [0; BLOCK];
    let mut reversed = Vec::new();
    let mut terminated = false;
    let mut emit = |bytes: &mut Vec<u8>, crlf: bool| -> io::Result<bool> {
        bytes.reverse();
        if crlf && bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
        let line = std::str::from_utf8(bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if let Some(item) = select(line) {
            result.push(item);
        }
        bytes.clear();
        Ok(result.len() == limit)
    };
    'scan: while pos > 0 {
        let len = pos.min(BLOCK as u64) as usize;
        pos -= len as u64;
        input.seek(SeekFrom::Start(pos))?;
        input.read_exact(&mut buf[..len])?;
        for (i, &byte) in buf[..len].iter().enumerate().rev() {
            if byte == b'\n' {
                if pos + i as u64 + 1 != end && emit(&mut reversed, terminated)? {
                    break 'scan;
                }
                terminated = true;
            } else {
                reversed.push(byte);
            }
        }
        if pos == 0 {
            emit(&mut reversed, terminated)?;
        }
    }
    result.reverse();
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn matches_str_lines_across_boundaries() {
        let long = format!("first\n中{}\r\nend", "a".repeat(BLOCK - 6));
        for text in ["", "\n", "\n\n", "a\r\nb\r", "a\n\nb\n", &long] {
            for n in 0..6 {
                let actual = matching(Cursor::new(text), n, |s| Some(s.to_owned())).unwrap();
                let mut expected: Vec<_> = text.lines().rev().take(n).collect();
                expected.reverse();
                assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn filtering_precedes_limit_and_skips_unread_prefix() {
        let text = format!("{}\nx1\ny\nx2\nx3\ny\n", "z".repeat(10 * BLOCK));
        let mut input = Cursor::new(text.as_bytes());
        let result = matching(&mut input, 2, |s| s.strip_prefix('x').map(str::to_owned)).unwrap();
        assert_eq!(result, ["2", "3"]);
        assert_eq!(input.position(), text.len() as u64);
    }
}
