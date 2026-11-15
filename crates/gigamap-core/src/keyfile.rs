//! Minimal GLib key-file (INI) reader, enough for Flatpak metadata and repo config.

#[derive(Debug, Default)]
pub struct KeyFile {
    sections: Vec<(String, Vec<(String, String)>)>,
}

impl KeyFile {
    pub fn parse(text: &str) -> Self {
        let mut sections: Vec<(String, Vec<(String, String)>)> = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                sections.push((name.to_string(), Vec::new()));
            } else if let (Some((k, v)), Some(sec)) = (line.split_once('='), sections.last_mut()) {
                sec.1.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        Self { sections }
    }

    pub fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.sections
            .iter()
            .filter(|(s, _)| s == section)
            .flat_map(|(_, kv)| kv)
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn sections(&self) -> impl Iterator<Item = (&str, &[(String, String)])> {
        self.sections
            .iter()
            .map(|(s, kv)| (s.as_str(), kv.as_slice()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_flatpak_metadata() {
        let k = KeyFile::parse(
            "[Runtime]\nname = org.x.GL\n\n[ExtensionOf]\nref = runtime/org.x/x86_64/1\n\n[Extension org.x.Locale]\ndirectory=share/runtime/locale\n",
        );
        assert_eq!(k.get("Runtime", "name"), Some("org.x.GL"));
        assert_eq!(k.get("ExtensionOf", "ref"), Some("runtime/org.x/x86_64/1"));
        assert_eq!(k.sections().count(), 3);
        assert_eq!(k.get("Runtime", "missing"), None);
    }
}
