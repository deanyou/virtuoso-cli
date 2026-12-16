use std::io::{self, Read, Seek, SeekFrom};

const BLOCK: usize = 16 * 1024;

pub(crate) fn matching<T>(
    mut input: impl Read + Seek,
    limit: usize,
    mut select: impl FnMut(&str) -> Option<T>,
) -> io::Result<Vec<T>> {
    let mut result = Vec::new();
    if limit == 0 {
        return Ok(result);
    }
    let mut pos = input.seek(SeekFrom::End(0))?;
    let mut buf = vec![0; BLOCK];
    let mut start = buf.len();
    let mut stop = start;
    let mut terminated = false;
    let mut emit = |bytes: &[u8], crlf: bool| -> io::Result<bool> {
        let line = std::str::from_utf8(bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let line = if crlf {
            line.strip_suffix('\r').unwrap_or(line)
        } else {
            line
        };
        if let Some(item) = select(line) {
            result.push(item);
        }
        Ok(result.len() == limit)
    };
    'scan: while pos > 0 {
        let len = pos.min(BLOCK as u64) as usize;
        pos -= len as u64;
        let carry = stop - start;
        if carry + len > buf.len() {
            buf.resize(buf.len() * 2, 0);
        }
        let split = buf.len() - carry;
        buf.copy_within(start..stop, split);
        start = split - len;
        stop = buf.len();
        input.seek(SeekFrom::Start(pos))?;
        input.read_exact(&mut buf[start..split])?;
        for i in (start..split).rev().filter(|&i| buf[i] == b'\n') {
            if (terminated || i + 1 < stop) && emit(&buf[i + 1..stop], terminated)? {
                break 'scan;
            }
            terminated = true;
            stop = i;
        }
        if pos == 0 {
            emit(&buf[start..stop], terminated)?;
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
        let huge = format!("a\n{}\r\n\nb", "中".repeat(BLOCK * 4));
        for text in ["", "\n", "\n\n", "a\r\nb\r", "a\n\nb\n", &long, &huge] {
            for n in 0..6 {
                let actual = matching(Cursor::new(text), n, |s| Some(s.to_owned())).unwrap();
                let mut expected: Vec<_> = text.lines().rev().take(n).collect();
                expected.reverse();
                assert_eq!(actual, expected);
            }
        }
    }

    fn text_with_newline_at_offset_from_end(offset_from_end: usize) -> String {
        let len = 2 * BLOCK;
        let mut bytes = vec![b'x'; len];
        let pos = len - offset_from_end;
        bytes[pos] = b'\n';
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn newline_on_an_exact_block_boundary_splits_the_line() {
        for offset_from_end in [1, BLOCK - 1, BLOCK, BLOCK + 1] {
            let text = text_with_newline_at_offset_from_end(offset_from_end);
            let expected: Vec<_> = text.lines().collect();
            let actual = matching(Cursor::new(&text), usize::MAX, |s| Some(s.to_owned())).unwrap();
            assert_eq!(actual, expected, "newline {offset_from_end} bytes from end");
        }
    }

    #[test]
    fn trailing_newline_at_end_of_file_splits_the_line() {
        let mut text = text_with_newline_at_offset_from_end(1);
        text.push('\n');
        let expected: Vec<_> = text.lines().collect();
        let actual = matching(Cursor::new(&text), usize::MAX, |s| Some(s.to_owned())).unwrap();
        assert_eq!(actual, expected);
    }

    struct Counted<'a> {
        input: Cursor<&'a [u8]>,
        bytes: usize,
    }

    impl Read for Counted<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.input.read(buf)?;
            self.bytes += n;
            Ok(n)
        }
    }

    impl Seek for Counted<'_> {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.input.seek(pos)
        }
    }

    #[test]
    fn filtering_precedes_limit_and_skips_unread_prefix() {
        let text = format!("{}\nx1\ny\nx2\nx3\ny\n", "z".repeat(10 * BLOCK));
        let mut input = Counted {
            input: Cursor::new(text.as_bytes()),
            bytes: 0,
        };
        matching(&mut input, 0, |_| Some(())).unwrap();
        assert_eq!(input.bytes, 0);
        let result = matching(&mut input, 2, |s| s.strip_prefix('x').map(str::to_owned)).unwrap();
        assert_eq!(result, ["2", "3"]);
        assert_eq!(input.bytes, BLOCK);
    }
}
