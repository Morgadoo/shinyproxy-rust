/*
 * ShinyProxy
 *
 * Copyright (C) 2016-2026 Open Analytics
 *
 * ===========================================================================
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the Apache License as published by
 * The Apache Software Foundation, either version 2 of the License, or
 * (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * Apache License for more details.
 *
 * You should have received a copy of the Apache License
 * along with this program.  If not, see <http://www.apache.org/licenses/>
 */

//! Canonical YAML rendering, byte compatible with the Java implementation.
//!
//! The ShinyProxy instance id is the SHA-1 hash of the configuration file, parsed and written again as YAML
//! with sorted keys (`eu.openanalytics.containerproxy.util.Sha1#hash(Object)`), so that comments and key
//! order do not influence the id. The id ends up in the labels of the containers, so app recovery between a
//! Java server and this one only works when both compute the same bytes. This module therefore ports the
//! three steps of ShinyProxy 3.2.6 instead of approximating them:
//!
//! ```java
//! Object parsedConfig = new YAMLMapper().readValue(file, Object.class);        // 1. and 2.
//! YAMLMapper.builder()                                                         // 3.
//!     .configure(SerializationFeature.ORDER_MAP_ENTRIES_BY_KEYS, true)
//!     .configure(MapperFeature.SORT_PROPERTIES_ALPHABETICALLY, true)
//!     .build()
//!     .writeValueAsString(parsedConfig);
//! ```
//!
//! 1. the types of plain scalars follow `JsonScalarResolver` of snakeyaml-engine, which Jackson 3 uses: only
//!    `true`/`false`, `null`, the empty value and JSON numbers have a type. `yes`, `~`, `0x1F`, `017`, `.5`
//!    and `True` are strings (ShinyProxy 3.2.4 and older, with Jackson 2, gave some of them a type);
//! 2. an alias (`*name`) is the *name* of the anchor and a merge key (`<<`) is an ordinary key, because
//!    Jackson does not resolve them;
//! 3. the output is what the `Emitter` of snakeyaml-engine writes, including the folding of double quoted
//!    strings that pass column 80.
//!
//! `docs/COMPATIBILITY.md` has the reference program the golden files of the tests come from.

use saphyr_parser::{Event, Parser, ScalarStyle, Tag};
use serde_json::Value;

/// A YAML document with the types Jackson gives to its scalars.
#[derive(Debug, Clone, PartialEq)]
enum Node {
    /// Everything that is written without quotes: numbers, booleans and null.
    Literal(String),
    /// A string, always written with double quotes.
    Text(String),
    /// A list.
    Sequence(Vec<Node>),
    /// A mapping, sorted by key.
    Mapping(Vec<(String, Node)>),
}

/// Renders the value as canonical YAML (see the module documentation).
///
/// Use [`canonical_yaml_of`] for a configuration *file*: the type of a scalar like `~` or `yes` depends on how
/// it is written, which is no longer known in a [`Value`].
pub fn to_canonical_yaml(value: &Value) -> String {
    Emitter::render(&Node::from(value))
}

/// Renders a YAML document as canonical YAML; `None` when it cannot be read as one.
pub fn canonical_yaml_of(text: &str) -> Option<String> {
    let node = Reader {
        parser: Parser::new_from_str(text),
        text,
    }
    .document()?;
    Some(Emitter::render(&node))
}

impl From<&Value> for Node {
    fn from(value: &Value) -> Node {
        match value {
            Value::Null => Node::Literal("null".to_string()),
            Value::Bool(value) => Node::Literal(value.to_string()),
            Value::Number(number) if number.is_f64() => {
                Node::Literal(java_double(number.as_f64().unwrap_or_default()))
            }
            Value::Number(number) => Node::Literal(number.to_string()),
            Value::String(text) => Node::Text(text.clone()),
            Value::Array(items) => Node::Sequence(items.iter().map(Node::from).collect()),
            Value::Object(map) => Node::mapping(
                map.iter()
                    .map(|(key, value)| (key.clone(), Node::from(value)))
                    .collect(),
            ),
        }
    }
}

impl Node {
    /// A mapping with its keys in the order of `String.compareTo` (UTF-16 code units); the last value of a
    /// repeated key wins, as in a `LinkedHashMap`.
    fn mapping(mut entries: Vec<(String, Node)>) -> Node {
        entries.reverse();
        // the sort is stable, so the last occurrence of a key is now the first of its group
        entries.sort_by(|(left, _), (right, _)| left.encode_utf16().cmp(right.encode_utf16()));
        entries.dedup_by(|(later, _), (kept, _)| later == kept);
        Node::Mapping(entries)
    }

    /// The type of a scalar (`YAMLParser._decodeScalar`).
    fn scalar(text: &str, style: ScalarStyle, tag: Option<&Tag>) -> Node {
        // a tag of the YAML core schema decides, the non-specific tag `!` counts as no tag
        if let Some(tag) = tag.filter(|tag| !(tag.handle.is_empty() && tag.suffix == "!")) {
            let known = tag.is_yaml_core_schema() && !text.is_empty();
            return match tag.suffix.as_str() {
                "bool" if text.eq_ignore_ascii_case("true") => Node::Literal("true".to_string()),
                "bool" if text.eq_ignore_ascii_case("false") => Node::Literal("false".to_string()),
                "int" if known && is_json_integer(text) => Node::Literal(java_integer(text)),
                "float" if known => match text.parse() {
                    Ok(number) => Node::Literal(java_double(number)),
                    Err(_) => Node::Text(text.to_string()),
                },
                "null" if known => Node::Literal("null".to_string()),
                _ => Node::Text(text.to_string()),
            };
        }
        if style != ScalarStyle::Plain {
            return Node::Text(text.to_string());
        }
        match text {
            "" | "null" => Node::Literal("null".to_string()),
            "true" | "false" => Node::Literal(text.to_string()),
            _ if is_json_integer(text) => Node::Literal(java_integer(text)),
            _ if is_json_float(text) => {
                Node::Literal(java_double(text.parse().unwrap_or_default()))
            }
            _ => Node::Text(text.to_string()),
        }
    }
}

/// `^-?(0|[1-9][0-9]*)$`
fn is_json_integer(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    !digits.is_empty()
        && digits.bytes().all(|byte| byte.is_ascii_digit())
        && (digits == "0" || !digits.starts_with('0'))
}

/// `^-?(0|[1-9][0-9]*)(\.[0-9]*)?([eE][-+]?[0-9]+)?$`
fn is_json_float(text: &str) -> bool {
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent)),
        None => (text, None),
    };
    let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    is_json_integer(integer)
        && fraction.bytes().all(|byte| byte.is_ascii_digit())
        && exponent.is_none_or(|exponent| {
            let digits = exponent.strip_prefix(['-', '+']).unwrap_or(exponent);
            !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
        })
}

/// An integer of any size; the only one with two spellings is zero.
fn java_integer(text: &str) -> String {
    if text == "-0" { "0" } else { text }.to_string()
}

/// `Double.toString`: decimal notation between 10^-3 and 10^7, "computerized scientific notation" outside.
fn java_double(number: f64) -> String {
    if number.is_infinite() {
        return if number > 0.0 {
            "Infinity"
        } else {
            "-Infinity"
        }
        .to_string();
    }
    let size = number.abs();
    if number == 0.0 || (1e-3..1e7).contains(&size) {
        return format!("{number:?}");
    }
    let scientific = format!("{number:e}");
    match scientific.split_once('e') {
        Some((mantissa, exponent)) if mantissa.contains('.') => format!("{mantissa}E{exponent}"),
        Some((mantissa, exponent)) => format!("{mantissa}.0E{exponent}"),
        None => scientific,
    }
}

/// Builds the [`Node`] of the first document of a file from the events of the parser.
struct Reader<'input> {
    parser: Parser<'input, saphyr_parser::StrInput<'input>>,
    text: &'input str,
}

impl Reader<'_> {
    fn document(mut self) -> Option<Node> {
        loop {
            match self.parser.next()?.ok()?.0 {
                Event::StreamStart => {}
                Event::DocumentStart(_) => return self.next_node()?,
                _ => return None,
            }
        }
    }

    /// The next node; the outer `None` is a document that cannot be read, the inner one the end of the
    /// surrounding collection.
    fn next_node(&mut self) -> Option<Option<Node>> {
        let (event, span) = self.parser.next()?.ok()?;
        Some(match event {
            Event::Scalar(text, style, _, tag) => Some(Node::scalar(&text, style, tag.as_deref())),
            Event::Alias(_) => Some(Node::Text(self.alias_at(span.start.index()))),
            Event::SequenceStart(..) => {
                let mut items = Vec::new();
                while let Some(item) = self.next_node()? {
                    items.push(item);
                }
                Some(Node::Sequence(items))
            }
            Event::MappingStart(..) => {
                let mut entries = Vec::new();
                while let Some(key) = self.next_key()? {
                    entries.push((key, self.next_node()??));
                }
                Some(Node::mapping(entries))
            }
            Event::SequenceEnd | Event::MappingEnd => None,
            _ => return None,
        })
    }

    /// The next key of a mapping: always the text as it is written, without a type.
    fn next_key(&mut self) -> Option<Option<String>> {
        match self.parser.next()?.ok()?.0 {
            Event::Scalar(text, ..) => Some(Some(text.into_owned())),
            Event::MappingEnd => Some(None),
            // Jackson refuses anything but a scalar as key
            _ => None,
        }
    }

    /// The name of the alias (`*name`) that starts at a character of the file.
    fn alias_at(&self, index: usize) -> String {
        self.text
            .chars()
            .skip(index)
            .skip_while(|character| *character == '*')
            .take_while(|character| {
                !character.is_whitespace() && !matches!(character, ',' | '[' | ']' | '{' | '}')
            })
            .collect()
    }
}

/// The column after which snakeyaml folds a line.
const BEST_WIDTH: usize = 80;
/// Keys of this length or more are written with the explicit `? ` indicator.
const MAX_SIMPLE_KEY_LENGTH: usize = 128;
const INDENT: usize = 2;

/// The block style subset of `org.snakeyaml.engine.v2.emitter.Emitter` that Jackson uses.
///
/// The names and the order of the checks follow the Java code. Columns are counted in UTF-16 code units,
/// because that is what Java strings consist of and where lines are folded depends on it.
#[derive(Default)]
struct Emitter {
    out: String,
    column: usize,
    /// Indentation of the current block, `None` outside of the root node.
    indent: Option<usize>,
    /// Whether the last character was whitespace.
    whitespace: bool,
    /// Whether only indentation (or indicators) was written on this line.
    indention: bool,
}

impl Emitter {
    fn render(node: &Node) -> String {
        let mut emitter = Emitter {
            whitespace: true,
            indention: true,
            ..Emitter::default()
        };
        emitter.indicator("---", true, false, false);
        emitter.node(node, false);
        emitter.write_indent();
        emitter.out
    }

    fn node(&mut self, node: &Node, in_mapping: bool) {
        match node {
            Node::Literal(text) => self.plain(text, true),
            Node::Text(text) => {
                // the continuation lines of a folded string are indented one level further
                let outer = self.indent;
                self.indent = Some(outer.map_or(INDENT, |indent| indent + INDENT));
                self.double_quoted(text, true);
                self.indent = outer;
            }
            Node::Sequence(items) if items.is_empty() => {
                self.indicator("[", true, true, false);
                self.indicator("]", false, false, false);
            }
            Node::Mapping(entries) if entries.is_empty() => {
                self.indicator("{", true, true, false);
                self.indicator("}", false, false, false);
            }
            Node::Sequence(items) => {
                let outer = self.indent;
                // a list has the indentation of its key
                self.increase_indent(in_mapping && !self.indention);
                for item in items {
                    self.write_indent();
                    self.indicator("-", true, false, true);
                    self.node(item, false);
                }
                self.indent = outer;
            }
            Node::Mapping(entries) => {
                let outer = self.indent;
                self.increase_indent(false);
                for (key, value) in entries {
                    self.write_indent();
                    let simple = !key.is_empty()
                        && !key.contains('\n')
                        && key.encode_utf16().count() < MAX_SIMPLE_KEY_LENGTH;
                    if simple {
                        self.key(key, true);
                        self.indicator(":", false, false, false);
                    } else {
                        self.indicator("?", true, false, true);
                        let mapping = self.indent;
                        self.increase_indent(false);
                        self.key(key, false);
                        self.indent = mapping;
                        self.write_indent();
                        self.indicator(":", true, false, true);
                    }
                    self.node(value, true);
                }
                self.indent = outer;
            }
        }
    }

    fn key(&mut self, key: &str, simple: bool) {
        if needs_quotes(key) {
            self.double_quoted(key, !simple);
            return;
        }
        match key_style(key) {
            KeyStyle::Plain => self.plain(key, !simple),
            KeyStyle::SingleQuoted => self.single_quoted(key, !simple),
            KeyStyle::DoubleQuoted => self.double_quoted(key, !simple),
        }
    }

    fn write(&mut self, text: &str) {
        self.column += text.encode_utf16().count();
        self.out.push_str(text);
    }

    fn indicator(&mut self, text: &str, space_before: bool, whitespace: bool, indention: bool) {
        if !self.whitespace && space_before {
            self.write(" ");
        }
        self.whitespace = whitespace;
        self.indention = self.indention && indention;
        self.write(text);
    }

    fn increase_indent(&mut self, indentless: bool) {
        self.indent = Some(match self.indent {
            None => 0,
            Some(indent) if indentless => indent,
            Some(indent) => indent + INDENT,
        });
    }

    fn write_indent(&mut self) {
        let indent = self.indent.unwrap_or(0);
        if !self.indention || self.column > indent || (self.column == indent && !self.whitespace) {
            self.whitespace = true;
            self.indention = true;
            self.column = 0;
            self.out.push('\n');
        }
        if indent > self.column {
            self.whitespace = true;
            for _ in self.column..indent {
                self.write(" ");
            }
        }
    }

    /// Plain and single quoted scalars are folded at a single space between two words; `start` keeps the
    /// first word of a single quoted scalar on its line.
    fn words(&mut self, text: &str, split: bool, at_edges: bool, escape: impl Fn(&str) -> String) {
        let mut rest = text;
        while !rest.is_empty() {
            let word = rest.len() - rest.trim_start_matches(|character| character != ' ').len();
            let content = escape(&rest[..word]);
            self.write(&content);
            rest = &rest[word..];
            let spaces = rest.len() - rest.trim_start_matches(' ').len();
            if spaces == 0 {
                continue;
            }
            let inside = rest.len() < text.len() && rest.len() > spaces;
            if spaces == 1 && self.column > BEST_WIDTH && split && (at_edges || inside) {
                self.write_indent();
            } else {
                self.write(&" ".repeat(spaces));
            }
            rest = &rest[spaces..];
        }
    }

    fn plain(&mut self, text: &str, split: bool) {
        if !self.whitespace {
            self.write(" ");
        }
        self.whitespace = false;
        self.indention = false;
        self.words(text, split, true, str::to_string);
        self.whitespace = false;
        self.indention = false;
    }

    /// Only for text without line breaks (Jackson writes keys with control characters in double quotes).
    fn single_quoted(&mut self, text: &str, split: bool) {
        self.indicator("'", true, false, false);
        self.words(text, split, false, |word| word.replace('\'', "''"));
        self.indicator("'", false, false, false);
    }

    fn double_quoted(&mut self, text: &str, split: bool) {
        self.indicator("\"", true, false, false);
        let characters: Vec<char> = text.chars().collect();
        // the position of every character in the Java string
        let length: usize = characters
            .iter()
            .map(|character| character.len_utf16())
            .sum();
        let mut position = 0;
        // the characters that are read but not written yet
        let mut pending = String::new();

        for character in &characters {
            // Java looks at the second half of a surrogate pair when it decides about folding
            let end = position + character.len_utf16() - 1;
            let simple = matches!(character, ' '..='~') && !matches!(character, '"' | '\\');
            if !simple {
                let written = std::mem::take(&mut pending);
                self.write(&written);
                let escaped = escape(*character);
                self.write(&escaped);
            }
            // Java folds before a space, and also next to a character that was written as an escape (nothing
            // is pending then)
            let foldable = 0 < end && end + 1 < length && (*character == ' ' || pending.is_empty());
            // ... where its count of the pending characters is minus one
            let column = self.column + pending.len() - usize::from(!simple);
            if foldable && column > BEST_WIDTH && split {
                let mut written = std::mem::take(&mut pending);
                written.push('\\');
                self.write(&written);
                self.write_indent();
                self.whitespace = false;
                self.indention = false;
                // a line cannot start with a space, unless it is escaped
                let next = if simple {
                    Some(*character)
                } else {
                    text_at(&characters, position + character.len_utf16())
                };
                if next == Some(' ') {
                    self.write("\\");
                }
            }
            if simple {
                pending.push(*character);
            }
            position += character.len_utf16();
        }
        self.write(&pending);
        self.indicator("\"", false, false, false);
    }
}

/// The character at a position counted in UTF-16 code units.
fn text_at(characters: &[char], position: usize) -> Option<char> {
    let mut current = 0;
    for character in characters {
        if current == position {
            return Some(*character);
        }
        current += character.len_utf16();
    }
    None
}

/// How a character that is not printable ASCII is written between double quotes.
fn escape(character: char) -> String {
    match character {
        '"' => "\\\"".to_string(),
        '\\' => "\\\\".to_string(),
        '\0' => "\\0".to_string(),
        '\u{7}' => "\\a".to_string(),
        '\u{8}' => "\\b".to_string(),
        '\t' => "\\t".to_string(),
        '\n' => "\\n".to_string(),
        '\u{b}' => "\\v".to_string(),
        '\u{c}' => "\\f".to_string(),
        '\r' => "\\r".to_string(),
        '\u{1b}' => "\\e".to_string(),
        '\u{85}' => "\\N".to_string(),
        '\u{a0}' => "\\_".to_string(),
        character if is_printable(character) => character.to_string(),
        character if u32::from(character) <= 0xFF => format!("\\x{:02x}", u32::from(character)),
        character => format!("\\u{:04x}", u32::from(character)),
    }
}

/// `StreamReader.isPrintable`, for characters outside of ASCII.
fn is_printable(character: char) -> bool {
    matches!(character, '\u{a0}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..)
}

/// Keys that Jackson always quotes (`StringQuotingChecker.Default#needToQuoteName`): the empty key, the
/// words that some YAML version reads as a boolean or null, everything that starts like a number, and keys
/// with control characters.
fn needs_quotes(key: &str) -> bool {
    const RESERVED: &[&str] = &[
        "false", "False", "FALSE", "n", "N", "no", "No", "NO", "null", "Null", "NULL", "on", "On",
        "ON", "off", "Off", "OFF", "true", "True", "TRUE", "y", "Y", "yes", "Yes", "YES",
    ];
    key.is_empty()
        || key.starts_with(|first: char| {
            first == '~' || first.is_ascii_digit() || matches!(first, '-' | '+' | '.')
        })
        || RESERVED.contains(&key)
        || key.contains(|character| character < ' ')
}

#[derive(Debug, PartialEq, Eq)]
enum KeyStyle {
    Plain,
    SingleQuoted,
    DoubleQuoted,
}

/// The style of a key that Jackson does not quote (`Emitter.analyzeScalar` and `chooseScalarStyle`, for text
/// without line breaks in a block mapping).
fn key_style(key: &str) -> KeyStyle {
    let characters: Vec<char> = key.chars().collect();
    let is_blank = |character: char| matches!(character, ' ' | '\t' | '\0');

    let special = |character: char| {
        !matches!(character, ' '..='~') && character != '\u{85}' && !is_printable(character)
    };
    if characters.iter().any(|character| special(*character)) {
        return KeyStyle::DoubleQuoted;
    }

    let mut indicators = false;
    let mut preceded_by_blank = true;
    let mut followed_by_blank = characters.len() == 1 || is_blank(characters[1]);
    // positions are counted in UTF-16 code units in Java, but only the last two are compared with them
    for (index, character) in characters.iter().enumerate() {
        indicators |= match character {
            '#' if index > 0 => preceded_by_blank,
            '#' | ',' | '[' | ']' | '{' | '}' | '&' | '*' | '!' | '|' | '>' | '\'' | '"' | '%'
            | '@' | '`' => index == 0,
            '?' | '-' => index == 0 && followed_by_blank,
            ':' => followed_by_blank,
            _ => false,
        };
        preceded_by_blank = is_blank(*character);
        followed_by_blank = characters.get(index + 2).is_none_or(|next| is_blank(*next));
    }
    if indicators || key.starts_with(' ') || key.ends_with(' ') {
        KeyStyle::SingleQuoted
    } else {
        KeyStyle::Plain
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn renders_scalars_and_nesting() {
        let value = json!({
            "deep": {"a": {"b": {"c": 1}}},
            "empties": {"list": [], "map": {}},
            "nulls": {"explicit": null},
        });
        let yaml = to_canonical_yaml(&value);
        assert_eq!(
            yaml,
            "---\ndeep:\n  a:\n    b:\n      c: 1\nempties:\n  list: []\n  map: {}\nnulls:\n  explicit: null\n"
        );
    }

    #[test]
    fn renders_sequences_at_the_indentation_of_their_key() {
        let value = json!({"proxy": {"specs": [{"id": "a", "cmd": ["R", "-e"]}]}});
        let yaml = to_canonical_yaml(&value);
        assert_eq!(
            yaml,
            "---\nproxy:\n  specs:\n  - cmd:\n    - \"R\"\n    - \"-e\"\n    id: \"a\"\n"
        );
    }

    #[test]
    fn renders_nested_sequences() {
        let value = json!({"list_of_lists": [["a", "b"], ["c"]]});
        assert_eq!(
            to_canonical_yaml(&value),
            "---\nlist_of_lists:\n- - \"a\"\n  - \"b\"\n- - \"c\"\n"
        );
    }

    fn hash_input(yaml: &str) -> String {
        canonical_yaml_of(yaml).expect("yaml")
    }

    #[test]
    fn quotes_keys_only_when_needed() {
        let key = |key: &str| {
            let yaml = to_canonical_yaml(&json!({ key: 1 }));
            yaml.trim_start_matches("---\n").trim_end().to_string()
        };
        assert_eq!(key("kubernetes.io/hostname"), "kubernetes.io/hostname: 1");
        assert_eq!(key("with space"), "with space: 1");
        assert_eq!(key("a:b#c"), "a:b#c: 1");
        assert_eq!(key("*star"), "'*star': 1");
        assert_eq!(key("a: b"), "'a: b': 1");
        assert_eq!(key("a #b"), "'a #b': 1");
        assert_eq!(key("a: it's"), "'a: it''s': 1");
        assert_eq!(key("on"), "\"on\": 1");
        assert_eq!(key("y"), "\"y\": 1");
        assert_eq!(key("1.0.0"), "\"1.0.0\": 1");
        assert_eq!(key("-x"), "\"-x\": 1");
        assert_eq!(key("null"), "\"null\": 1");
        assert_eq!(key("a\nb"), "? \"a\\nb\"\n: 1");
        assert_eq!(key(""), "? \"\"\n: 1");
    }

    #[test]
    fn plain_scalars_have_the_types_of_jackson_3() {
        for text in [
            "yes",
            "no",
            "on",
            "off",
            "Yes",
            "True",
            "FALSE",
            "~",
            "Null",
            "017",
            "0o17",
            "0x1F",
            "0b101",
            "1_000",
            "1:30",
            "2020-01-01",
            ".5",
            "+12",
            "+.5",
            "00",
            "1.0.0",
            "=",
        ] {
            assert_eq!(
                hash_input(&format!("k: {text}\n")),
                format!("---\nk: \"{text}\"\n"),
                "{text} is a string"
            );
        }
        for (text, rendered) in [
            ("true", "true"),
            ("null", "null"),
            ("", "null"),
            ("-0", "0"),
            ("-0.0", "-0.0"),
            ("1.", "1.0"),
            ("1.50", "1.5"),
            ("1e3", "1000.0"),
            ("1e21", "1.0E21"),
            ("1.5e-7", "1.5E-7"),
            ("12345678.5", "1.23456785E7"),
            ("0.001", "0.001"),
            ("1e400", "Infinity"),
            (
                "123456789012345678901234567890",
                "123456789012345678901234567890",
            ),
            ("!!str 12", "\"12\""),
            ("!!int \"5\"", "5"),
            ("\"\"", "\"\""),
            ("'~'", "\"~\""),
        ] {
            assert_eq!(
                hash_input(&format!("k: {text}\n")),
                format!("---\nk: {rendered}\n"),
                "{text}"
            );
        }
    }

    #[test]
    fn aliases_and_merge_keys_are_not_resolved() {
        assert_eq!(
            hash_input("a: &x {b: 1}\nc: *x\nd:\n  <<: *x\n  e: [*x, 2]\n"),
            "---\na:\n  b: 1\nc: \"x\"\nd:\n  <<: \"x\"\n  e:\n  - \"x\"\n  - 2\n"
        );
    }

    #[test]
    fn long_strings_are_folded_after_column_80() {
        assert_eq!(
            hash_input(&format!("description: {}\n", "word ".repeat(30))),
            "---\ndescription: \"word word word word word word word word word word word word word word\\\n  \
             \\ word word word word word word word word word word word word word word word word\"\n"
        );
    }

    #[test]
    fn only_the_first_document_counts_and_broken_files_have_none() {
        assert_eq!(hash_input("a: 1\n---\nb: 2\n"), "---\na: 1\n");
        assert_eq!(hash_input("a: 1\na: 2\n"), "---\na: 2\n");
        assert_eq!(canonical_yaml_of("a: [1\n"), None);
        assert_eq!(canonical_yaml_of(""), None);
    }

    #[test]
    fn escapes_strings_like_snakeyaml() {
        let quoted = |text: &str| to_canonical_yaml(&json!(text));
        assert_eq!(quoted("he said \"hi\""), "--- \"he said \\\"hi\\\"\"\n");
        assert_eq!(quoted("line1\nline2"), "--- \"line1\\nline2\"\n");
        assert_eq!(quoted("a\tb"), "--- \"a\\tb\"\n");
        assert_eq!(quoted("a\\b"), "--- \"a\\\\b\"\n");
        assert_eq!(quoted("héllo → ✓ 😀"), "--- \"héllo → ✓ 😀\"\n");
        assert_eq!(quoted("\u{7f}\u{a0}"), "--- \"\\x7f\\_\"\n");
    }
}
