//! Minimal reader for Valve's KeyValues text format (`.vdf`, `.acf`), enough
//! for Steam's library list and app manifests.
//!
//! The format is nested `"key" "value"` and `"key" { … }` pairs. Keys are
//! case-insensitive; `//` starts a comment; `[$WIN32]`-style conditions are
//! ignored.

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Str(String),
    Obj(Obj),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Obj(pub Vec<(String, Value)>);

impl Obj {
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v)
    }

    pub fn str(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            Value::Str(s) => Some(s),
            Value::Obj(_) => None,
        }
    }

    pub fn obj(&self, key: &str) -> Option<&Obj> {
        match self.get(key)? {
            Value::Obj(o) => Some(o),
            Value::Str(_) => None,
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v))
    }
}

#[derive(Debug, PartialEq)]
enum Tok {
    Str(String),
    Open,
    Close,
}

fn tokens(text: &str) -> Vec<Tok> {
    let mut out = Vec::new();
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '{' => out.push(Tok::Open),
            '}' => out.push(Tok::Close),
            '"' => {
                let mut s = String::new();
                while let Some(c) = it.next() {
                    match c {
                        '"' => break,
                        '\\' => match it.next() {
                            Some('n') => s.push('\n'),
                            Some('t') => s.push('\t'),
                            Some(other) => s.push(other),
                            None => break,
                        },
                        _ => s.push(c),
                    }
                }
                out.push(Tok::Str(s));
            }
            '/' if it.peek() == Some(&'/') => {
                for c in it.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            '[' => {
                for c in it.by_ref() {
                    if c == ']' {
                        break;
                    }
                }
            }
            c if c.is_whitespace() => {}
            _ => {
                // Unquoted token: runs until whitespace or a brace.
                let mut s = String::from(c);
                while let Some(&n) = it.peek() {
                    if n.is_whitespace() || n == '{' || n == '}' || n == '"' {
                        break;
                    }
                    s.push(n);
                    it.next();
                }
                out.push(Tok::Str(s));
            }
        }
    }
    out
}

/// Parse a whole file into its top-level pairs. Malformed input yields
/// whatever could be read before the problem.
pub fn parse(text: &str) -> Obj {
    let toks = tokens(text);
    let mut pos = 0;
    parse_obj(&toks, &mut pos)
}

fn parse_obj(toks: &[Tok], pos: &mut usize) -> Obj {
    let mut obj = Obj::default();
    while *pos < toks.len() {
        let key = match &toks[*pos] {
            Tok::Str(k) => k.clone(),
            Tok::Close => {
                *pos += 1;
                return obj;
            }
            Tok::Open => {
                // Stray brace: skip the nested block.
                *pos += 1;
                parse_obj(toks, pos);
                continue;
            }
        };
        *pos += 1;
        match toks.get(*pos) {
            Some(Tok::Str(v)) => {
                obj.0.push((key, Value::Str(v.clone())));
                *pos += 1;
            }
            Some(Tok::Open) => {
                *pos += 1;
                let child = parse_obj(toks, pos);
                obj.0.push((key, Value::Obj(child)));
            }
            Some(Tok::Close) | None => {}
        }
    }
    obj
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_library_folders() {
        // Both the current format and the old one where entries are plain paths.
        let v = parse(
            r#"
            "libraryfolders"
            {
                "0" { "path" "/home/a/.local/share/Steam" "apps" { "400" "123" } }
                // a comment
                "1"  "/mnt/games\\lib"
                "contentstatsid" "-1" [$LINUX]
            }"#,
        );
        let lf = v.obj("LibraryFolders").unwrap();
        assert_eq!(
            lf.obj("0").unwrap().str("path"),
            Some("/home/a/.local/share/Steam")
        );
        assert_eq!(
            lf.obj("0").unwrap().obj("apps").unwrap().str("400"),
            Some("123")
        );
        assert_eq!(lf.str("1"), Some("/mnt/games\\lib"));
        assert_eq!(lf.str("contentstatsid"), Some("-1"));
    }
}
