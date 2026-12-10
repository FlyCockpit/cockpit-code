//! `HOME` is read from the process environment: this binary has one test, so
//! nothing else reads it meanwhile.

#[test]
fn only_an_absolute_home_is_the_users_home() {
    let set = |name: &str, value: &str| unsafe { std::env::set_var(name, value) };
    let absolute = std::env::temp_dir();
    set("HOME", absolute.to_str().unwrap());
    assert_eq!(code_config::user_home(), Some(absolute.clone()));
    for relative in ["", "home", "./home"] {
        set("HOME", relative);
        let home = code_config::user_home();
        // Windows falls back to the profile directory.
        #[cfg(unix)]
        assert_eq!(home, None, "{relative:?}");
        assert!(home.is_none_or(|home| home.is_absolute()), "{relative:?}");
    }
    // On Windows the profile directory stands in for a missing or relative
    // `HOME`, and it too counts only when absolute.
    #[cfg(windows)]
    {
        set("USERPROFILE", absolute.to_str().unwrap());
        set("HOME", "relative");
        assert_eq!(code_config::user_home(), Some(absolute));
        unsafe { std::env::remove_var("HOME") };
        set("USERPROFILE", "relative");
        assert_eq!(code_config::user_home(), None);
    }
}
