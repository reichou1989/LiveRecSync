//! Shared version normalization and comparison used by App, Agent and component checks.

pub fn normalize_version(raw: &str, max_parts: usize) -> String {
    let Some(start) = raw.find(|c: char| c.is_ascii_digit()) else { return String::new() };
    let mut parts = Vec::new();
    for part in raw[start..].split('.') {
        let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() { break; }
        parts.push(digits);
        if parts.len() == max_parts.max(1) { break; }
    }
    parts.join(".")
}

pub fn normalize_ffmpeg_version(raw: &str) -> String {
    normalize_version(raw, 2)
}

pub fn version_parts(v: &str) -> Vec<u64> {
    let head = v.trim();
    let Some(start) = head.find(|c: char| c.is_ascii_digit()) else { return Vec::new() };
    let numeric = head[start..].split(|c: char| !c.is_ascii_digit() && c != '.').find(|s| !s.is_empty()).unwrap_or("");
    numeric.split('.').map(|x| x.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse::<u64>().unwrap_or(0)).collect()
}

pub fn version_lt(a: &str, b: &str) -> bool {
    let (a, b) = (version_parts(a), version_parts(b));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y { return x < y; }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn normalizes_component_and_app_versions() {
        assert_eq!(normalize_ffmpeg_version("n9.1-55-g7b14643730-20261221"), "9.1");
        assert_eq!(normalize_version("v2.14.1", 3), "2.14.1");
        assert_eq!(normalize_version("1.0.34", 3), "1.0.34");
        assert_eq!(normalize_version("garbage", 3), "");
        assert!(!version_lt("n9.1-55", "9.1"));
        assert!(version_lt("n9.0-55", "9.1"));
        assert!(!version_lt("v2.14.1", "2.14.1"));
        assert!(version_lt("2.14", "2.14.1"));
    }
}
