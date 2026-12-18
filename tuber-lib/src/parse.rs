use crate::model::StatValue;
use std::collections::{BTreeMap, HashMap};

/// Parse simple YAML `key: value` lines into a map.
pub fn parse_yaml_map(yaml: &str) -> HashMap<&str, &str> {
    let mut map = HashMap::new();
    for line in yaml.lines() {
        if line.starts_with("---") {
            continue;
        }
        if let Some((key, val)) = line.split_once(": ") {
            map.insert(key.trim(), val.trim().trim_matches('"'));
        }
    }
    map
}

/// Parse simple YAML list (`- item`) lines.
pub fn parse_yaml_list(yaml: &str) -> Vec<String> {
    yaml.lines()
        .filter_map(|line| line.strip_prefix("- ").map(|s| s.trim().to_string()))
        .collect()
}

/// Get a string value from the map.
pub fn get_str(map: &HashMap<&str, &str>, key: &str) -> String {
    map.get(key).unwrap_or(&"").to_string()
}

/// Get a u64 value from the map, defaulting to 0.
pub fn get_u64(map: &HashMap<&str, &str>, key: &str) -> u64 {
    map.get(key)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// Get an f64 value from the map, defaulting to 0.0.
pub fn get_f64(map: &HashMap<&str, &str>, key: &str) -> f64 {
    map.get(key)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0)
}

/// Get a bool value from the map (checks for "true").
pub fn get_bool(map: &HashMap<&str, &str>, key: &str) -> bool {
    map.get(key).map(|v| *v == "true").unwrap_or(false)
}

/// A stats reply's fields, taken out as they're read, so that [`rest`] is the
/// ones nothing here knows.
///
/// [`rest`]: Self::rest
pub(crate) struct Fields<'a>(HashMap<&'a str, &'a str>);

impl<'a> Fields<'a> {
    pub fn parse(yaml: &'a str) -> Self {
        Self(yaml.lines().filter_map(|line| line.split_once(": ")).map(|(k, v)| (k.trim(), v.trim())).collect())
    }

    /// The fields of a `list-jobs` line: `tube=emails pri=100`.
    pub fn words(line: &'a str) -> Self {
        Self(line.split(' ').filter_map(|word| word.split_once('=')).collect())
    }

    /// A field as it was sent, if it was.
    pub fn take(&mut self, key: &str) -> Option<&'a str> {
        self.0.remove(key)
    }

    pub fn str(&mut self, key: &str) -> String {
        self.0.remove(key).unwrap_or("").trim_matches('"').to_string()
    }

    /// 0 if it's absent, as from an older server.
    pub fn u64(&mut self, key: &str) -> u64 {
        self.0.remove(key).and_then(|v| v.parse().ok()).unwrap_or(0)
    }

    /// A field an older server had another name for: `key`, or else `older`.
    pub fn u64_renamed(&mut self, key: &str, older: &str) -> u64 {
        let older = self.u64(older);
        if self.0.contains_key(key) { self.u64(key) } else { older }
    }

    pub fn f64(&mut self, key: &str) -> f64 {
        self.0.remove(key).and_then(|v| v.parse().ok()).unwrap_or(0.0)
    }

    pub fn bool(&mut self, key: &str) -> bool {
        self.0.remove(key) == Some("true")
    }

    /// A YAML flow list of numbers: `[42, 57]`. Empty for `[]`, and if it's
    /// absent, as from an older server.
    pub fn u64_list(&mut self, key: &str) -> Vec<u64> {
        let Some(list) = self.0.remove(key) else {
            return Vec::new();
        };
        let items = list.strip_prefix('[').and_then(|l| l.strip_suffix(']')).unwrap_or(list);
        items.split(',').filter_map(|n| n.trim().parse().ok()).collect()
    }

    /// What's left, by the names the structs' own fields have in JSON:
    /// `time-ready-p95` is `time_ready_p95`.
    pub fn rest(self) -> BTreeMap<String, StatValue> {
        self.0.into_iter().map(|(k, v)| (k.replace('-', "_"), StatValue::parse(v))).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_yaml_map() {
        let yaml = "---\nversion: 0.2.11\nuptime: 12345\ncurrent-jobs-ready: 42\n";
        let map = parse_yaml_map(yaml);
        assert_eq!(map.get("version"), Some(&"0.2.11"));
        assert_eq!(map.get("uptime"), Some(&"12345"));
        assert_eq!(map.get("current-jobs-ready"), Some(&"42"));
    }

    #[test]
    fn test_parse_yaml_list() {
        let yaml = "---\n- default\n- emails\n- webhooks\n";
        let list = parse_yaml_list(yaml);
        assert_eq!(list, vec!["default", "emails", "webhooks"]);
    }

    #[test]
    fn test_get_u64() {
        let yaml = "count: 42\nbad: notanumber\n";
        let map = parse_yaml_map(yaml);
        assert_eq!(get_u64(&map, "count"), 42);
        assert_eq!(get_u64(&map, "bad"), 0);
        assert_eq!(get_u64(&map, "missing"), 0);
    }
}
