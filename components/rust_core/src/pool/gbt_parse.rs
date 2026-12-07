//! A streaming reader for the JSON-RPC answer of `getblocktemplate`: the
//! answer of a full mainnet block is 2–4 MB of JSON, mostly the hex of the
//! transactions, so it is read in chunks as it arrives and only the fields a
//! block needs are kept, the transaction data decoded to bytes on the fly.
//! A DOM parse would hold the text and its copy at once.
//!
//! Kept: `result.{version, previousblockhash, bits, curtime, height,
//! coinbasevalue, default_witness_commitment}`,
//! `result.transactions[].{txid, data}`, and `error.message`. Everything
//! else is skipped, at any depth.

use super::gbt::{Template, Tx};

/// What went wrong with an answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// not JSON as expected
    Syntax(&'static str),
    /// the node answered with an error
    Rpc(String),
    /// a needed field is missing or malformed
    Field(&'static str),
}

/// Where in the document a value or member sits.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Place {
    /// the top-level object
    Root,
    /// `result` (an object)
    Result,
    /// `result.transactions` (an array)
    Txs,
    /// an element of `result.transactions`
    Tx,
    /// `error` (an object)
    ErrorObj,
    /// anything else
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Field {
    None,
    Version,
    PrevHash,
    Bits,
    Curtime,
    Height,
    CoinbaseValue,
    Commitment,
    Txid,
    Data,
    ErrorMessage,
    /// `result` itself, or `error` when not an object (null = no error)
    ResultSlot,
    ErrorSlot,
    TxsSlot,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    /// before a value (after `:`, `[` or `,` in an array)
    Value,
    /// in an object, before a key or `}`
    Key,
    /// after a key, before `:`
    Colon,
    /// after a value, before `,` or the closing bracket
    After,
    /// in a key string
    KeyStr { escape: bool },
    /// in a value string
    Str { escape: bool },
    /// in a number or a literal (`true`, `false`, `null`)
    Scalar,
    /// after the top-level value
    Done,
}

struct Frame {
    place: Place,
    /// an object (else an array)
    object: bool,
}

/// The reader: `feed()` the answer in pieces, then `finish()`.
pub struct Parser {
    stack: Vec<Frame>,
    state: State,
    /// the field of the value or key being read
    field: Field,
    /// a key, or a short scalar or string value
    buf: Vec<u8>,
    /// a pending hex digit of `data`
    nibble: Option<u8>,
    /// the `error` member was there and not null
    error: bool,
    error_message: Option<String>,
    tpl: Template,
    have: u8,
    tx: Tx,
    tx_have: u8,
}

const HAVE_VERSION: u8 = 1;
const HAVE_PREV: u8 = 2;
const HAVE_BITS: u8 = 4;
const HAVE_TIME: u8 = 8;
const HAVE_HEIGHT: u8 = 16;
const HAVE_VALUE: u8 = 32;
const HAVE_ALL: u8 = 63;
/// a short string or number longer than this is not one we keep
const MAX_SHORT: usize = 256;

fn hex_digit(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn hex_bytes(s: &[u8]) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    s.chunks(2)
        .map(|p| Some(hex_digit(p[0])? << 4 | hex_digit(p[1])?))
        .collect()
}

fn hash_internal(s: &[u8]) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut h = [0u8; 32];
    // Decode the display-order hash directly into internal byte order.
    for (out, pair) in h.iter_mut().rev().zip(s.chunks_exact(2)) {
        *out = hex_digit(pair[0])? << 4 | hex_digit(pair[1])?;
    }
    Some(h)
}

impl Default for Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl Parser {
    pub fn new() -> Self {
        Self {
            stack: Vec::new(),
            state: State::Value,
            field: Field::None,
            buf: Vec::with_capacity(MAX_SHORT),
            nibble: None,
            error: false,
            error_message: None,
            tpl: Template::default(),
            have: 0,
            tx: Tx::default(),
            tx_have: 0,
        }
    }

    fn place(&self) -> Place {
        self.stack.last().map_or(Place::Root, |f| f.place)
    }

    /// The field of a member `key` in the current object.
    fn member(&self, key: &[u8]) -> Field {
        match (self.place(), key) {
            (Place::Root, b"result") => Field::ResultSlot,
            (Place::Root, b"error") => Field::ErrorSlot,
            (Place::Result, b"version") => Field::Version,
            (Place::Result, b"previousblockhash") => Field::PrevHash,
            (Place::Result, b"bits") => Field::Bits,
            (Place::Result, b"curtime") => Field::Curtime,
            (Place::Result, b"height") => Field::Height,
            (Place::Result, b"coinbasevalue") => Field::CoinbaseValue,
            (Place::Result, b"default_witness_commitment") => Field::Commitment,
            (Place::Result, b"transactions") => Field::TxsSlot,
            (Place::Tx, b"txid") => Field::Txid,
            (Place::Tx, b"data") => Field::Data,
            (Place::ErrorObj, b"message") => Field::ErrorMessage,
            _ => Field::None,
        }
    }

    /// The place of a container opened as the value of `field`.
    fn container(&self, field: Field, object: bool) -> Place {
        match (field, object, self.place()) {
            (Field::ResultSlot, true, _) => Place::Result,
            (Field::ErrorSlot, true, _) => Place::ErrorObj,
            (Field::TxsSlot, false, _) => Place::Txs,
            // the elements of `transactions`
            (_, true, Place::Txs) => Place::Tx,
            _ => Place::Other,
        }
    }

    fn open(&mut self, object: bool) -> Result<(), Error> {
        let place = if self.stack.is_empty() {
            if !object {
                return Err(Error::Syntax("not an object"));
            }
            Place::Root
        } else {
            self.container(self.field, object)
        };
        if place == Place::ErrorObj {
            self.error = true;
        }
        if place == Place::Tx {
            self.tx = Tx::default();
            self.tx_have = 0;
        }
        self.stack.push(Frame { place, object });
        self.state = if object { State::Key } else { State::Value };
        Ok(())
    }

    fn close(&mut self, object: bool) -> Result<(), Error> {
        let f = self.stack.pop().ok_or(Error::Syntax("unbalanced"))?;
        if f.object != object {
            return Err(Error::Syntax("mismatched bracket"));
        }
        if f.place == Place::Tx {
            if self.tx_have != 3 {
                return Err(Error::Field("transaction"));
            }
            // the hex was decoded into a growing buffer: give back the rest
            self.tx.data.shrink_to_fit();
            self.tpl.transactions.push(core::mem::take(&mut self.tx));
        }
        self.state = if self.stack.is_empty() {
            State::Done
        } else {
            State::After
        };
        Ok(())
    }

    /// A complete string value.
    fn string(&mut self) -> Result<(), Error> {
        let s = self.buf.as_slice();
        match self.field {
            Field::PrevHash => {
                self.tpl.prev_hash = hash_internal(s).ok_or(Error::Field("previousblockhash"))?;
                self.have |= HAVE_PREV;
            }
            Field::Bits => {
                let b = core::str::from_utf8(s)
                    .ok()
                    .and_then(|b| u32::from_str_radix(b, 16).ok());
                self.tpl.bits = b.ok_or(Error::Field("bits"))?;
                self.have |= HAVE_BITS;
            }
            Field::Commitment => {
                self.tpl.witness_commitment =
                    Some(hex_bytes(s).ok_or(Error::Field("default_witness_commitment"))?);
            }
            Field::Txid => {
                self.tx.txid = hash_internal(s).ok_or(Error::Field("txid"))?;
                self.tx_have |= 1;
            }
            Field::Data => {
                if self.nibble.take().is_some() {
                    return Err(Error::Field("data"));
                }
                self.tx_have |= 2;
            }
            Field::ErrorMessage => {
                self.error_message = Some(String::from_utf8_lossy(s).into_owned());
            }
            // `error` as a string
            Field::ErrorSlot => {
                self.error = true;
                self.error_message = Some(String::from_utf8_lossy(s).into_owned());
            }
            _ => {}
        }
        self.buf.clear();
        self.state = State::After;
        Ok(())
    }

    /// A complete number or literal.
    fn scalar(&mut self) -> Result<(), Error> {
        let s = self.buf.as_slice();
        let n = || {
            core::str::from_utf8(s)
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
        };
        match self.field {
            Field::Version => {
                self.tpl.version = n().ok_or(Error::Field("version"))? as u32;
                self.have |= HAVE_VERSION;
            }
            Field::Curtime => {
                self.tpl.curtime = n().ok_or(Error::Field("curtime"))? as u32;
                self.have |= HAVE_TIME;
            }
            Field::Height => {
                self.tpl.height = n().ok_or(Error::Field("height"))? as u32;
                self.have |= HAVE_HEIGHT;
            }
            Field::CoinbaseValue => {
                self.tpl.coinbase_value = n().ok_or(Error::Field("coinbasevalue"))?;
                self.have |= HAVE_VALUE;
            }
            // `error` as a literal: only `null` is no error
            Field::ErrorSlot if s != b"null" => self.error = true,
            _ => {}
        }
        self.buf.clear();
        self.state = State::After;
        Ok(())
    }

    /// Reads the next piece of the answer.
    pub fn feed(&mut self, chunk: &[u8]) -> Result<(), Error> {
        let mut i = 0;
        while i < chunk.len() {
            // inside a string: up to the next quote or escape at once (the
            // transaction hex is nearly all of the answer)
            if self.state == (State::Str { escape: false }) {
                let rest = &chunk[i..];
                let n = rest
                    .iter()
                    .position(|&c| c == b'"' || c == b'\\')
                    .unwrap_or(rest.len());
                if n > 0 {
                    self.str_run(&rest[..n])?;
                    i += n;
                    continue;
                }
            }
            self.byte(chunk[i])?;
            i += 1;
        }
        Ok(())
    }

    /// Characters of a string value without quote or escape.
    fn str_run(&mut self, mut run: &[u8]) -> Result<(), Error> {
        match self.field {
            Field::Data => {
                let bad = Error::Field("data");
                if let Some(hi) = self.nibble.take() {
                    self.tx
                        .data
                        .push(hi << 4 | hex_digit(run[0]).ok_or(bad.clone())?);
                    run = &run[1..];
                }
                self.tx.data.reserve(run.len() / 2);
                let mut pairs = run.chunks_exact(2);
                for p in &mut pairs {
                    match (hex_digit(p[0]), hex_digit(p[1])) {
                        (Some(h), Some(l)) => self.tx.data.push(h << 4 | l),
                        _ => return Err(bad),
                    }
                }
                if let [c] = pairs.remainder() {
                    self.nibble = Some(hex_digit(*c).ok_or(bad)?);
                }
                Ok(())
            }
            // a string nobody needs: not kept
            Field::None => Ok(()),
            _ => run.iter().try_for_each(|&c| self.push_short(c)),
        }
    }

    fn byte(&mut self, c: u8) -> Result<(), Error> {
        match self.state {
            State::Str { escape } => {
                if escape {
                    self.state = State::Str { escape: false };
                    // hex and the fields kept never need an escape; keep the
                    // escaped character as it is
                    return self.push_str(c);
                }
                match c {
                    b'\\' => self.state = State::Str { escape: true },
                    b'"' => self.string()?,
                    _ => self.push_str(c)?,
                }
                Ok(())
            }
            State::KeyStr { escape } => {
                if escape {
                    self.state = State::KeyStr { escape: false };
                    return self.push_short(c);
                }
                match c {
                    b'\\' => self.state = State::KeyStr { escape: true },
                    b'"' => {
                        self.field = self.member(&self.buf);
                        self.buf.clear();
                        self.state = State::Colon;
                    }
                    _ => self.push_short(c)?,
                }
                Ok(())
            }
            State::Scalar => {
                if matches!(c, b',' | b'}' | b']') || c.is_ascii_whitespace() {
                    self.scalar()?;
                    return self.byte(c);
                }
                self.push_short(c)
            }
            _ if c.is_ascii_whitespace() => Ok(()),
            State::Value => match c {
                b'{' => self.open(true),
                b'[' => self.open(false),
                b']' if self.stack.last().is_some_and(|f| !f.object) => self.close(false),
                b'"' => {
                    self.buf.clear();
                    self.state = State::Str { escape: false };
                    Ok(())
                }
                b'-' | b'0'..=b'9' | b't' | b'f' | b'n' => {
                    self.buf.clear();
                    self.buf.push(c);
                    self.state = State::Scalar;
                    Ok(())
                }
                _ => Err(Error::Syntax("value expected")),
            },
            State::Key => match c {
                b'"' => {
                    self.buf.clear();
                    self.state = State::KeyStr { escape: false };
                    Ok(())
                }
                b'}' => self.close(true),
                _ => Err(Error::Syntax("key expected")),
            },
            State::Colon => match c {
                b':' => {
                    self.state = State::Value;
                    Ok(())
                }
                _ => Err(Error::Syntax("':' expected")),
            },
            State::After => match c {
                b',' => {
                    let object = self.stack.last().is_some_and(|f| f.object);
                    self.field = Field::None;
                    self.state = if object { State::Key } else { State::Value };
                    Ok(())
                }
                b'}' => self.close(true),
                b']' => self.close(false),
                _ => Err(Error::Syntax("',' expected")),
            },
            State::Done => Err(Error::Syntax("data after the answer")),
        }
    }

    /// A character of a string value: the transaction data is decoded at
    /// once, other values we keep are short.
    fn push_str(&mut self, c: u8) -> Result<(), Error> {
        if self.field == Field::Data {
            let d = hex_digit(c).ok_or(Error::Field("data"))?;
            match self.nibble.take() {
                Some(hi) => self.tx.data.push(hi << 4 | d),
                None => self.nibble = Some(d),
            }
            return Ok(());
        }
        if self.field == Field::None {
            // a string nobody needs (e.g. a long `coinbaseaux` or a txid of
            // `depends`): not kept
            return Ok(());
        }
        self.push_short(c)
    }

    fn push_short(&mut self, c: u8) -> Result<(), Error> {
        if self.buf.len() >= MAX_SHORT {
            return Err(Error::Syntax("value too long"));
        }
        self.buf.push(c);
        Ok(())
    }

    /// The template, once the whole answer was read.
    pub fn finish(mut self) -> Result<Template, Error> {
        if self.state == State::Scalar && self.stack.is_empty() {
            self.scalar()?;
        }
        if self.state != State::Done {
            return Err(Error::Syntax("incomplete answer"));
        }
        if self.error {
            return Err(Error::Rpc(
                self.error_message.unwrap_or_else(|| "error".into()),
            ));
        }
        if self.have != HAVE_ALL {
            return Err(Error::Field("template"));
        }
        Ok(self.tpl)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::ajson;

    /// A template with nested members the reader has to skip.
    const ANSWER: &str = r#"{"result":{"capabilities":["proposal"],"version":536870912,"rules":["csv","!segwit","taproot"],"vbavailable":{},"vbrequired":0,"previousblockhash":"0f9188f13cb7b2c71f2a335e3a4fc328bf5beb436012afca590b1a11466e2206","transactions":[{"data":"0200000001aa","txid":"1111111111111111111111111111111111111111111111111111111111111111","hash":"2222222222222222222222222222222222222222222222222222222222222222","depends":[],"fee":1000,"sigops":4,"weight":561},{"data":"02000000","txid":"3333333333333333333333333333333333333333333333333333333333333333","hash":"4444444444444444444444444444444444444444444444444444444444444444","depends":[1],"fee":-5,"sigops":1,"weight":400}],"coinbaseaux":{"flags":""},"coinbasevalue":5000002302,"longpollid":"0f91x","target":"7fffff0000000000000000000000000000000000000000000000000000000000","mintime":1296688603,"mutable":["time","transactions","prevblock"],"noncerange":"00000000ffffffff","sigoplimit":80000,"sizelimit":4000000,"weightlimit":4000000,"curtime":1733150000,"bits":"207fffff","height":137,"default_witness_commitment":"6a24aa21a9ed0000000000000000000000000000000000000000000000000000000000000000"},"error":null,"id":1}"#;

    fn parse_in(text: &[u8], chunk: usize) -> Result<Template, Error> {
        let mut p = Parser::new();
        for c in text.chunks(chunk) {
            p.feed(c)?;
        }
        p.finish()
    }

    #[test]
    fn same_as_the_dom_parse_in_any_chunking() {
        let doc = ajson::deserialize(ANSWER.as_bytes()).unwrap();
        let want = Template::from_json(doc.get("result")).unwrap();
        for chunk in [1, 2, 3, 7, 64, 1000, ANSWER.len()] {
            assert_eq!(
                parse_in(ANSWER.as_bytes(), chunk),
                Ok(want.clone()),
                "chunk {chunk}"
            );
        }
        assert_eq!(want.transactions.len(), 2);
        assert_eq!(want.transactions[0].data, [2, 0, 0, 0, 1, 0xaa]);
        assert_eq!(want.coinbase_value, 5_000_002_302);
    }

    #[test]
    fn rzo_parser_reuses_short_buffer_across_chunks() {
        let want = parse_in(ANSWER.as_bytes(), ANSWER.len()).unwrap();
        for chunk in [1, 3, 64, 4096] {
            let mut parser = Parser::new();
            let ptr = parser.buf.as_ptr();
            let capacity = parser.buf.capacity();
            assert!(capacity >= MAX_SHORT);
            for bytes in ANSWER.as_bytes().chunks(chunk) {
                parser.feed(bytes).unwrap();
                assert_eq!(parser.buf.as_ptr(), ptr);
                assert_eq!(parser.buf.capacity(), capacity);
            }
            assert_eq!(parser.finish(), Ok(want.clone()));
        }
    }

    #[test]
    fn rzo_fixed_hash_decoder_matches_reference() {
        let input = b"000102030405060708090a0B0c0D0e0F101112131415161718191a1B1c1D1e1F";
        let mut expected = [0u8; 32];
        for (i, b) in expected.iter_mut().rev().enumerate() {
            *b = i as u8;
        }
        assert_eq!(hash_internal(input), Some(expected));
        assert_eq!(hash_internal(&input[..63]), None);
        assert_eq!(hash_internal(&input[..62]), None);
        let mut invalid = *input;
        invalid[63] = b'g';
        assert_eq!(hash_internal(&invalid), None);
        let mut too_long = input.to_vec();
        too_long.extend_from_slice(b"00");
        assert_eq!(hash_internal(&too_long), None);
    }

    #[test]
    fn rpc_errors_and_broken_answers() {
        let e = r#"{"result":null,"error":{"code":-9,"message":"Bitcoin Core is in initial sync and waiting for blocks..."},"id":1}"#;
        assert_eq!(
            parse_in(e.as_bytes(), 5),
            Err(Error::Rpc(
                "Bitcoin Core is in initial sync and waiting for blocks...".into()
            ))
        );
        assert!(matches!(
            parse_in(&ANSWER.as_bytes()[..500], 64),
            Err(Error::Syntax(_))
        ));
        let bad_hex = ANSWER.replace("0200000001aa", "0200000001ax");
        assert_eq!(parse_in(bad_hex.as_bytes(), 9), Err(Error::Field("data")));
        let no_height = ANSWER.replace("\"height\":137,", "");
        assert_eq!(
            parse_in(no_height.as_bytes(), 9),
            Err(Error::Field("template"))
        );
    }
}
