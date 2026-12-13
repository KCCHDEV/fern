//! Fern core: single source of truth (SQLite, sync, Google/Graph clients, AI parser).
//! M0 scaffold only; real modules arrive from M1.

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_is_set() {
        assert!(!super::version().is_empty());
    }
}
