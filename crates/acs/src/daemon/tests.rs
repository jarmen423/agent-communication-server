use super::*;
use crate::prop_support::{config, nasty_string};
use proptest::prelude::*;

/// How systemd reads a setting's value, for the syntax `up` writes: words
/// split at spaces, `"…"` quoting with `\\` and `\"` escapes, then `%%`
/// for `%` (any other `%` starts a specifier) and, in `ExecStart=`, `$$`
/// for `$` (any other `$` can start a variable). `None` outside of that.
fn systemd_words(value: &str, exec: bool) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut chars = value.chars().peekable();
    while chars.peek().is_some() {
        let mut word = String::new();
        if chars.next_if_eq(&'"').is_some() {
            loop {
                match chars.next()? {
                    '"' => break,
                    '\\' => word.push(chars.next().filter(|c| matches!(c, '\\' | '"'))?),
                    c => word.push(c),
                }
            }
        } else {
            while let Some(c) = chars.next_if(|c| *c != ' ') {
                if matches!(c, '"' | '\'' | '\\') {
                    return None;
                }
                word.push(c);
            }
        }
        if chars.next().is_some_and(|c| c != ' ') {
            return None;
        }
        let mut literal = String::new();
        let mut word = word.chars();
        while let Some(c) = word.next() {
            if (c == '%' || (exec && c == '$')) && word.next() != Some(c) {
                return None;
            }
            literal.push(c);
        }
        words.push(literal);
    }
    Some(words)
}

/// The five predefined XML entities; `None` for any other `&`.
fn xml_unescape(mut text: &str) -> Option<String> {
    let mut out = String::new();
    while let Some(at) = text.find('&') {
        out.push_str(&text[..at]);
        text = &text[at..];
        let entities = [
            ("&amp;", '&'),
            ("&lt;", '<'),
            ("&gt;", '>'),
            ("&quot;", '"'),
            ("&apos;", '\''),
        ];
        let (entity, c) = entities.into_iter().find(|(e, _)| text.starts_with(e))?;
        out.push(c);
        text = &text[entity.len()..];
    }
    out.push_str(text);
    Some(out)
}

#[test]
fn exec_start_keeps_a_dollar_literal() {
    // Regression: ExecStart= substitutes `${VAR}` and `$VAR`, so an
    // executable under a directory named `${HOME}` ran another path.
    let unit = systemd_unit("/opt/a${HOME}b/$X/acs", "/srv/$acs").unwrap();
    let exec = "\nExecStart=\"/opt/a$${HOME}b/$$X/acs\" up --foreground\n";
    assert!(unit.contains(exec), "{unit}");
    // Environment= takes `$` literally: it stays single there.
    assert!(
        unit.contains("\nEnvironment=\"ACS_HOME=/srv/$acs\"\n"),
        "{unit}"
    );
}

fn path() -> impl Strategy<Value = String> {
    prop_oneof![
        2 => "/[A-Za-z0-9 ._/$%{}\"'\\\\-]{0,40}",
        3 => nasty_string(),
    ]
}

proptest! {
    #![proptest_config(config())]

    /// The unit has the template's lines and nothing more: a value can't
    /// end its line, and systemd reads each value back exactly. Only a
    /// value with a control character (CR, LF, NUL, …) is refused.
    #[test]
    fn unit_values_stay_inside_their_directives(exe in path(), root in path()) {
        let template = systemd_unit("/acs", "/home").unwrap();
        let control = exe.chars().chain(root.chars()).any(char::is_control);
        let Ok(unit) = systemd_unit(&exe, &root) else {
            prop_assert!(control);
            return Ok(());
        };
        prop_assert!(!control);
        prop_assert!(!unit.contains(['\r', '\0']));
        prop_assert_eq!(unit.matches('\n').count(), template.matches('\n').count());
        for (line, expected) in unit.split('\n').zip(template.split('\n')) {
            if expected.starts_with("ExecStart=") {
                let words = line.strip_prefix("ExecStart=").and_then(|v| systemd_words(v, true));
                prop_assert_eq!(words, Some(vec![exe.clone(), "up".into(), "--foreground".into()]));
            } else if expected.starts_with("Environment=") {
                let words = line.strip_prefix("Environment=").and_then(|v| systemd_words(v, false));
                prop_assert_eq!(words, Some(vec![format!("ACS_HOME={root}")]));
            } else {
                prop_assert_eq!(line, expected);
            }
        }
    }

    /// A plist value can't close its element or start markup, and launchd
    /// reads it back exactly. (`'` needs no escape in element content.)
    #[test]
    fn plist_values_cannot_leave_their_element(value in nasty_string()) {
        let escaped = xml_escape(&value);
        prop_assert!(!escaped.contains(['<', '>', '"']));
        prop_assert_eq!(xml_unescape(&escaped), Some(value));
    }
}
