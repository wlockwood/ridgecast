//! Bound new alternative catalogs before serde_json unescapes strings or
//! serde_yaml builds its event tape. This pass does not construct a value
//! tree. Typed validation remains authoritative for the actual data.
use crate::analysis::alternative::{MAX_EDITS, MAX_OPTIONS};
use serde::de::IgnoredAny;
use std::{cell::Cell, ffi::c_void, mem::MaybeUninit};
use unsafe_libyaml::*;

const LIMIT: &str = "Saved alternative input limit exceeded";
const INVALID: &str = "Invalid network document or alternative structure";
const CANCEL: &str = "Network load canceled.";
const KIB: usize = 1024;
// Encoded budgets leave room for quoting, escapes and indentation. Typed
// decoding separately enforces compact-JSON size and exact text limits.
const SCALAR: usize = 64 * KIB;
const EDIT: usize = 512 * KIB;
const ROW: usize = 2 * 1024 * KIB;
const CATALOG: usize = 16 * 1024 * KIB;

#[derive(Clone, Copy, PartialEq)]
enum Scope {
    Recovery,
    Network,
    Config,
    Catalog,
    Row,
    Edits,
    Edit,
    Other,
}

struct Frame {
    scope: Scope,
    next: Option<Scope>,
    items: usize,
    start: usize,
    events: usize,
}

#[derive(PartialEq)]
enum Event<'a> {
    Map,
    List,
    End,
    Scalar(&'a [u8]),
    Alias,
}

struct Guard {
    root: Scope,
    stack: Vec<Frame>,
    catalogs: usize,
    active: bool,
    envelope_alias: bool,
    alternatives_word: bool,
}

impl Guard {
    fn new(root: Scope) -> Self {
        Self {
            root,
            stack: Vec::new(),
            catalogs: 0,
            active: false,
            envelope_alias: false,
            alternatives_word: false,
        }
    }

    fn bounded(&self) -> bool {
        use Scope::*;
        self.active
            || self.stack.last().is_none_or(|f| {
                matches!(f.scope, Recovery | Network | Config) && f.next != Some(Other)
            })
    }

    fn event(&mut self, event: Event<'_>, start: usize, end: usize) -> Result<(), &'static str> {
        use Scope::*;
        if self.active {
            for frame in &mut self.stack {
                let (bytes, count) = match frame.scope {
                    Catalog => (CATALOG, 128 * KIB),
                    Row => (ROW, 68 * KIB),
                    Edit => (EDIT, 32 * KIB),
                    _ => continue,
                };
                frame.events += 1;
                if frame.events > count || end.saturating_sub(frame.start) > bytes {
                    return Err(LIMIT);
                }
            }
            if event == Event::Alias {
                return Err("Use literal values instead of YAML aliases in saved alternatives.");
            }
        }
        if event == Event::End {
            if self.stack.pop().ok_or(INVALID)?.scope == Catalog {
                self.active = false;
            }
            return Ok(());
        }

        // Alias keys or an aliased config can move a catalog outside its
        // checked path. Keep ordinary legacy aliases when there is no catalog.
        self.alternatives_word |= event == Event::Scalar(b"alternatives");
        self.envelope_alias |= event == Event::Alias && self.bounded();
        if self.alternatives_word && self.envelope_alias {
            return Err("Use literal YAML keys and config for projects with alternatives.");
        }
        let scope = if let Some(parent) = self.stack.last_mut() {
            match parent.scope {
                Catalog | Edits => {
                    let (cap, item) = if parent.scope == Catalog {
                        (MAX_OPTIONS, Row)
                    } else {
                        (MAX_EDITS, Edit)
                    };
                    parent.items += 1;
                    if parent.items > cap {
                        return Err(LIMIT);
                    }
                    item
                }
                Recovery | Network | Config | Row => {
                    if let Some(child) = parent.next.take() {
                        child
                    } else {
                        parent.next = Some(match (parent.scope, &event) {
                            (Recovery, Event::Scalar(b"state" | b"saved_state")) => Network,
                            (Network, Event::Scalar(b"config")) => Config,
                            (Config, Event::Scalar(b"alternatives")) => Catalog,
                            (Row, Event::Scalar(b"edits")) => Edits,
                            _ => Other,
                        });
                        Other
                    }
                }
                _ => Other,
            }
        } else {
            self.root
        };
        match scope {
            Catalog => {
                self.catalogs += 1;
                if self.catalogs > if self.root == Recovery { 2 } else { 1 } {
                    return Err(INVALID);
                }
                self.active = true;
                if event != Event::List {
                    return Err(INVALID);
                }
            }
            Edits if event != Event::List => return Err(INVALID),
            Recovery | Row | Edit if event != Event::Map => return Err(INVALID),
            _ => {}
        }
        if self.active
            && (end.saturating_sub(start) > EDIT
                || matches!(event, Event::Scalar(value) if value.len() > SCALAR))
        {
            return Err(LIMIT);
        }
        if matches!(event, Event::List | Event::Map) {
            if self.stack.len() >= 128 {
                return Err("Network nesting limit exceeded.");
            }
            self.stack.push(Frame {
                scope,
                next: None,
                items: 0,
                start,
                events: 1,
            });
        }
        Ok(())
    }
}

pub(crate) fn check(
    input: &str,
    json: bool,
    recovery: bool,
    canceled: &dyn Fn() -> bool,
) -> Result<bool, String> {
    let mut guard = Guard::new(if recovery {
        Scope::Recovery
    } else {
        Scope::Network
    });
    if json {
        json_events(input, &mut guard, canceled)?;
    } else {
        yaml_events(input, &mut guard, canceled)?;
    }
    if canceled() {
        return Err(CANCEL.into());
    }
    if !guard.stack.is_empty() {
        return Err(INVALID.into());
    }
    Ok(guard.catalogs != 0)
}

// Only serde_json consumes scalar tokens, including quotes, escaped quotes,
// backslashes and Unicode. Never decode a potentially large string to find
// a field name. Structural separators are validated by the typed reader.
fn json_events(input: &str, guard: &mut Guard, canceled: &dyn Fn() -> bool) -> Result<(), String> {
    let mut pos = 0;
    while pos < input.len() {
        if canceled() {
            return Err(CANCEL.into());
        }
        let start = pos;
        let first = input.as_bytes()[pos];
        pos += 1;
        let decoded;
        let event = match first {
            b'{' => Event::Map,
            b'[' => Event::List,
            b'}' | b']' => Event::End,
            b' ' | b'\t' | b'\n' | b'\r' | b':' | b',' => continue,
            _ => {
                // Bound even the scan of a single escaped catalog value.
                // A truncated prefix that ends inside a token cannot authorize it.
                let rest = &input.as_bytes()[start..];
                let available = if guard.active {
                    rest.len().min(SCALAR + 3)
                } else {
                    rest.len()
                };
                // IgnoredAny skips a complete scalar without unescaping it or
                // reserving a special object key in unrelated JSON extensions.
                let mut tokens = serde_json::Deserializer::from_slice(&rest[..available])
                    .into_iter::<IgnoredAny>();
                tokens.next().ok_or(INVALID)?.map_err(|e| {
                    if available < rest.len() {
                        LIMIT.to_owned()
                    } else {
                        e.to_string()
                    }
                })?;
                let raw = &rest[..tokens.byte_offset()];
                pos = start + raw.len();
                if guard.active && raw.len() > SCALAR + 2 {
                    return Err(LIMIT.into());
                }
                // Longest recognized ASCII key, fully escaped.
                if first == b'"'
                    && raw.len() <= 6 * b"alternatives".len() + 2
                    && guard.stack.last().is_some_and(|frame| {
                        matches!(
                            frame.scope,
                            Scope::Recovery | Scope::Network | Scope::Config | Scope::Row
                        ) && frame.next.is_none()
                    })
                {
                    if raw.contains(&b'\\') {
                        decoded =
                            serde_json::from_slice::<String>(raw).map_err(|e| e.to_string())?;
                        Event::Scalar(decoded.as_bytes())
                    } else {
                        Event::Scalar(&raw[1..raw.len() - 1])
                    }
                } else {
                    Event::Scalar(b"")
                }
            }
        };
        // serde_json rejects the container that exhausts its depth budget.
        // Include the recovery wrapper as well as the embedded network.
        if guard.stack.len() >= 127 && matches!(event, Event::Map | Event::List) {
            return Err("JSON nesting limit exceeded. Keep at most 127 levels of arrays and objects including the outer document.".into());
        }
        guard.event(event, start, pos)?;
    }
    Ok(())
}

// Keep libyaml's read-ahead bounded before a scalar can grow in its scanner.
// The callback receives a shared reference, and only advances the byte cursor.
// All mutation is synchronous and local to a single parser invocation.
struct Source<'a> {
    bytes: &'a [u8],
    pos: Cell<usize>,
    ceiling: Cell<usize>,
    canceled: &'a dyn Fn() -> bool,
}

unsafe fn read(data: *mut c_void, out: *mut u8, size: u64, written: *mut u64) -> i32 {
    // SAFETY: installed by yaml_events for the lifetime of source. Libyaml
    // supplies distinct, writable output and count buffers for this callback.
    let source = unsafe { &*data.cast::<Source<'_>>() };
    let pos = source.pos.get();
    let remaining = source.bytes.len() - pos;
    let n = remaining
        .min(size as usize)
        .min(source.ceiling.get().saturating_sub(pos));
    if (source.canceled)() || (remaining != 0 && n == 0) {
        return 0;
    }
    unsafe {
        if n != 0 {
            std::ptr::copy_nonoverlapping(source.bytes.as_ptr().add(pos), out, n);
        }
        *written = n as u64;
    }
    source.pos.set(pos + n);
    1
}

struct Parser(MaybeUninit<yaml_parser_t>);
impl Drop for Parser {
    fn drop(&mut self) {
        // SAFETY: only constructed after successful initialization.
        unsafe { yaml_parser_delete(self.0.as_mut_ptr()) }
    }
}
struct Token(yaml_event_t);
impl Drop for Token {
    fn drop(&mut self) {
        // SAFETY: owns exactly one successfully parsed event.
        unsafe { yaml_event_delete(&mut self.0) }
    }
}

fn yaml_events(
    input: &str,
    guard: &mut Guard,
    canceled: &dyn Fn() -> bool,
) -> Result<(), &'static str> {
    let source = Source {
        bytes: input.as_bytes(),
        pos: Cell::new(0),
        ceiling: Cell::new(0),
        canceled,
    };
    let mut storage = MaybeUninit::uninit();
    // SAFETY: storage is writable, never read before success. Source outlives
    // the parser, is immovable while in use, and is only accessed by shared
    // reference. Parser and Token clean up even on early return.
    if !unsafe { yaml_parser_initialize(storage.as_mut_ptr()) }.ok {
        return Err(INVALID);
    }
    let mut parser = Parser(storage);
    unsafe {
        yaml_parser_set_input(
            parser.0.as_mut_ptr(),
            read,
            std::ptr::from_ref(&source).cast_mut().cast(),
        )
    }
    loop {
        if canceled() {
            return Err(CANCEL);
        }
        source.ceiling.set(if guard.bounded() {
            source.pos.get().saturating_add(SCALAR)
        } else {
            input.len()
        });
        let mut slot = MaybeUninit::uninit();
        // SAFETY: parser is live, the out parameter is fresh for every event.
        if !unsafe { yaml_parser_parse(parser.0.as_mut_ptr(), slot.as_mut_ptr()) }.ok {
            return Err(if canceled() {
                CANCEL
            } else if source.pos.get() >= source.ceiling.get() && source.pos.get() < input.len() {
                if guard.active {
                    LIMIT
                } else {
                    "YAML key or leading text exceeds the 64 KiB scan limit. Shorten the key or use JSON."
                }
            } else {
                INVALID
            });
        }
        // SAFETY: successful parse initializes the discriminant, marks and
        // active union member. Scalar bytes are valid until Token drops.
        let token = Token(unsafe { slot.assume_init() });
        let event = match token.0.type_ {
            YAML_MAPPING_START_EVENT => Event::Map,
            YAML_SEQUENCE_START_EVENT => Event::List,
            YAML_MAPPING_END_EVENT | YAML_SEQUENCE_END_EVENT => Event::End,
            YAML_ALIAS_EVENT => Event::Alias,
            YAML_SCALAR_EVENT => {
                let value = unsafe { token.0.data.scalar };
                Event::Scalar(if value.length == 0 {
                    &[]
                } else {
                    unsafe { std::slice::from_raw_parts(value.value, value.length as usize) }
                })
            }
            YAML_STREAM_END_EVENT => return Ok(()),
            _ => continue,
        };
        guard.event(
            event,
            token.0.start_mark.index as usize,
            token.0.end_mark.index as usize,
        )?;
    }
}
