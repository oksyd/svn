//! Encoding for the `ra_svn` wire protocol.

use super::SvnItem;

pub(crate) struct WireEncoder<'a> {
    out: &'a mut Vec<u8>,
    depth: usize,
}

impl<'a> WireEncoder<'a> {
    pub(crate) fn new(out: &'a mut Vec<u8>) -> Self {
        Self { out, depth: 0 }
    }

    // svnserve consumes one separator before switching to the SASL security
    // layer. Any extra whitespace would become part of the first protected frame.
    fn end_item(&mut self) {
        self.out.push(if self.depth == 0 { b'\n' } else { b' ' });
    }

    pub(crate) fn item(&mut self, item: &SvnItem) {
        match item {
            SvnItem::Word(w) => self.word(w),
            SvnItem::Number(n) => self.number(*n),
            SvnItem::Bool(b) => self.bool(*b),
            SvnItem::String(s) => self.string_bytes(s),
            SvnItem::List(items) => {
                self.list_start();
                for item in items {
                    self.item(item);
                }
                self.list_end();
            }
        }
    }

    pub(crate) fn word(&mut self, word: &str) {
        self.out.extend_from_slice(word.as_bytes());
        self.end_item();
    }

    pub(crate) fn number(&mut self, n: u64) {
        encode_decimal_u64(n, self.out);
        self.end_item();
    }

    pub(crate) fn bool(&mut self, b: bool) {
        self.word(if b { "true" } else { "false" });
    }

    pub(crate) fn string_bytes(&mut self, bytes: &[u8]) {
        encode_decimal_u64(bytes.len() as u64, self.out);
        self.out.push(b':');
        self.out.extend_from_slice(bytes);
        self.end_item();
    }

    pub(crate) fn string_str(&mut self, s: &str) {
        self.string_bytes(s.as_bytes());
    }

    pub(crate) fn list_start(&mut self) {
        self.out.extend_from_slice(b"( ");
        self.depth += 1;
    }

    pub(crate) fn list_end(&mut self) {
        self.depth -= 1;
        self.out.push(b')');
        self.end_item();
    }
}

fn encode_decimal_u64(mut n: u64, out: &mut Vec<u8>) {
    if n == 0 {
        out.push(b'0');
        return;
    }
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    while n > 0 {
        let digit = (n % 10) as u8;
        n /= 10;
        i -= 1;
        buf[i] = b'0' + digit;
    }
    out.extend_from_slice(&buf[i..]);
}

pub(crate) fn encode_command_item(command: &str, params: &SvnItem, out: &mut Vec<u8>) {
    let mut enc = WireEncoder::new(out);
    enc.list_start();
    enc.word(command);
    enc.item(params);
    enc.list_end();
}
