//! YAML loading, via the `saphyr` crate (a YAML 1.2 parser).
//!
//! The parsed document is turned into a small tree that keeps each value's
//! line number, so config errors can say where the problem is. Every scalar
//! becomes a string, written as it appears in the file: the config layer
//! decides whether `4096` is a number, and a firmware revision `1.10` stays
//! `1.10` instead of becoming the float 1.1.

use saphyr::{LoadableYamlNode, MarkedYaml, Scalar, YamlData};

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// `key:` with nothing after it, `~` or `null`.
    Null(usize),
    Scalar(String, usize),
    Map(Vec<(String, Value)>, usize),
    Seq(Vec<Value>, usize),
}

impl Value {
    /// The 1-based line the value starts on, for error messages.
    pub fn line(&self) -> usize {
        match self {
            Value::Null(l) | Value::Scalar(_, l) | Value::Map(_, l) | Value::Seq(_, l) => *l,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Value::Null(_) => "nothing",
            Value::Scalar(..) => "a single value",
            Value::Map(..) => "a `key: value` block",
            Value::Seq(..) => "a list",
        }
    }
}

pub fn parse(src: &str) -> Result<Value, String> {
    let docs = MarkedYaml::load_from_str(src)
        .map_err(|e| format!("line {}: {}", e.marker().line(), e.info()))?;
    match docs.as_slice() {
        [] => Ok(Value::Null(1)),
        [doc] => convert(src, doc),
        [_, second, ..] => {
            Err(format!("line {}: only one YAML document per file is supported", second.span.start.line()))
        }
    }
}

fn convert(src: &str, node: &MarkedYaml) -> Result<Value, String> {
    let line = node.span.start.line();
    Ok(match &node.data {
        YamlData::Value(Scalar::Null) => Value::Null(line),
        YamlData::Value(Scalar::String(s)) => Value::Scalar(s.to_string(), line),
        YamlData::Value(other) => Value::Scalar(source_text(src, node).unwrap_or_else(|| scalar_text(other)), line),
        YamlData::Representation(s, ..) => Value::Scalar(s.to_string(), line),
        YamlData::Sequence(items) => {
            Value::Seq(items.iter().map(|i| convert(src, i)).collect::<Result<_, _>>()?, line)
        }
        YamlData::Mapping(map) => {
            let mut entries = Vec::with_capacity(map.len());
            for (k, v) in map.iter() {
                let key = match convert(src, k)? {
                    Value::Scalar(s, _) => s,
                    other => {
                        return Err(format!("line {}: a key must be a single value, not {}", other.line(), other.kind()))
                    }
                };
                entries.push((key, convert(src, v)?));
            }
            Value::Map(entries, line)
        }
        YamlData::Tagged(..) => return Err(format!("line {line}: YAML tags (`!...`) are not supported here")),
        YamlData::Alias(_) => return Err(format!("line {line}: unresolved alias")),
        YamlData::BadValue => return Err(format!("line {line}: invalid value")),
    })
}

/// The scalar exactly as written. Spans count characters, not bytes.
fn source_text(src: &str, node: &MarkedYaml) -> Option<String> {
    let (start, end) = (node.span.start.index(), node.span.end.index());
    let text: String = src.chars().skip(start).take(end.checked_sub(start)?).collect();
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn scalar_text(s: &Scalar) -> String {
    match s {
        Scalar::Null => String::new(),
        Scalar::Boolean(b) => b.to_string(),
        Scalar::Integer(i) => i.to_string(),
        Scalar::FloatingPoint(f) => f.to_string(),
        Scalar::String(s) => s.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str, l: usize) -> Value {
        Value::Scalar(v.to_string(), l)
    }

    #[test]
    fn mappings_and_nesting() {
        let v = parse("a: 1\nb:\n  c: two words\n  d: \"x # y\"\ne:\n").unwrap();
        let Value::Map(top, 1) = v else { panic!("{v:?}") };
        assert_eq!(top[0], ("a".into(), s("1", 1)));
        assert_eq!(top[1].1, Value::Map(vec![("c".into(), s("two words", 3)), ("d".into(), s("x # y", 4))], 3));
        assert!(matches!(top[2].1, Value::Null(_)));
    }

    #[test]
    fn sequences_of_mappings() {
        let v = parse("list:\n  - volume: vm1   # c\n    nsid: 1\n  - volume: 'it''s'\n  - plain\n").unwrap();
        let Value::Map(top, _) = v else { panic!() };
        let Value::Seq(items, _) = &top[0].1 else { panic!("{:?}", top[0].1) };
        assert_eq!(items[0], Value::Map(vec![("volume".into(), s("vm1", 2)), ("nsid".into(), s("1", 3))], 2));
        assert_eq!(items[1], Value::Map(vec![("volume".into(), s("it's", 4))], 4));
        assert_eq!(items[2], s("plain", 5));
    }

    #[test]
    fn scalars_keep_their_written_form() {
        let v = parse("fw: 1.10\nhex: 0x10\nyes: true\nurl: http://a:80/b\nsize: 64G\n").unwrap();
        let Value::Map(top, _) = v else { panic!() };
        let got: Vec<_> = top.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        assert_eq!(
            got,
            [
                ("fw", s("1.10", 1)),
                ("hex", s("0x10", 2)),
                ("yes", s("true", 3)),
                ("url", s("http://a:80/b", 4)),
                ("size", s("64G", 5)),
            ]
        );
    }

    #[test]
    fn full_yaml_is_accepted() {
        let v = parse("base: &b\n  type: ram\nvol: *b\nflow: {a: 1, b: [x, y]}\ntext: |\n  two\n  lines\n").unwrap();
        let Value::Map(top, _) = v else { panic!() };
        // An alias yields a copy of the anchored value, reported at the alias.
        assert!(matches!(&top[1].1, Value::Map(e, _) if e[0] == ("type".into(), s("ram", 2))));
        assert!(matches!(&top[2].1, Value::Map(e, _) if e.len() == 2));
        assert_eq!(top[3].1, s("two\nlines\n", 5));
    }

    #[test]
    fn errors_carry_a_line() {
        for (src, line) in [("a: 1\na: 2\n", "line 2"), ("a: 1\n  b: 2\n", "line 2"), ("a: \"open\n", "line ")] {
            let e = parse(src).unwrap_err();
            assert!(e.starts_with(line), "{src:?}: {e}");
        }
        assert!(parse("a: 1\n---\nb: 2\n").unwrap_err().contains("one YAML document"));
    }

    #[test]
    fn empty_and_comment_only() {
        assert_eq!(parse("").unwrap(), Value::Null(1));
        assert!(matches!(parse("---\n# nothing\n").unwrap(), Value::Null(_)));
    }
}
