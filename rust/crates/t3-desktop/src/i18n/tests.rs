use super::*;

/// Runs `check` with the app in `language`. The language belongs to the whole program, so the
/// tests that change it take turns.
fn with<T>(language: &str, check: impl FnOnce() -> T) -> T {
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _turn = TURN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    select(language);
    let checked = check();
    select("en");
    checked
}

#[test]
fn messages_follow_the_webs_files() {
    let threads = |count: u32| tr!("Link {count} threads", count);
    let shown = |language: &str| with(language, || [1, 3, 5].map(threads).join("|"));
    println!("{}", shown("pl"));
    println!("{}", shown("en"));
}
