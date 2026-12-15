//! PowerShell values for `acs env --shell powershell`, whose output is run
//! with `| Out-String | Invoke-Expression`.
//!
//! A value is written as an expression of printable ASCII only: runs of
//! printable ASCII in single quotes, with `'` doubled, and every other
//! character as `[char]0xNNNN` (one per UTF-16 unit), joined with ` + `.
//!
//! - PowerShell ends a single-quoted string at `'` and also at the
//!   typographic quotes U+2018–U+201B. Those never appear inside a string
//!   here, so no value can end one early: not a `NATS_URL` such as
//!   `wss://h’; Start-Process calc; ’` from a hostile control plane, nor a
//!   profile path such as `C:\Users\O’Brien`.
//! - PowerShell decodes a native program's output with the console code page,
//!   not UTF-8, so non-ASCII text written as-is would arrive garbled. As
//!   `[char]` units it arrives exactly.

/// `value` as a PowerShell expression that evaluates to exactly `value`.
pub fn quote(value: &str) -> String {
    let mut terms: Vec<String> = Vec::new();
    let mut run = String::new();
    for c in value.chars() {
        if c == ' ' || c.is_ascii_graphic() {
            if c == '\'' {
                run.push('\'');
            }
            run.push(c);
            continue;
        }
        // `[char]` + `[char]` adds numbers: the first term is always a string.
        if !run.is_empty() || terms.is_empty() {
            terms.push(format!("'{run}'"));
            run.clear();
        }
        let mut units = [0u16; 2];
        for unit in c.encode_utf16(&mut units) {
            terms.push(format!("[char]0x{unit:04X}"));
        }
    }
    if !run.is_empty() || terms.is_empty() {
        terms.push(format!("'{run}'"));
    }
    terms.join(" + ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{rngs::StdRng, Rng, SeedableRng};

    /// The characters PowerShell's tokenizer treats as a single quote
    /// (`IsSingleQuote`: `'` and U+2018–U+201B).
    const QUOTES: [char; 5] = ['\'', '\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}'];

    /// `$env:<NAME> = <expr>` read the way PowerShell's tokenizer reads it,
    /// for the expressions `quote` writes: single-quoted strings (opened and
    /// closed by any of `QUOTES`, a doubled quote standing for its second
    /// character) and `[char]0xNNNN`, joined by ` + `. `None` when the line
    /// is anything else: a string ended early, a stray token, a second
    /// statement.
    fn assignment(line: &str) -> Option<(String, String)> {
        let rest = line.strip_prefix("$env:")?;
        let (name, expr) = rest.split_once(" = ")?;
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return None;
        }
        let mut units: Vec<u16> = Vec::new();
        let mut chars = expr.chars().peekable();
        loop {
            match chars.next()? {
                open if QUOTES.contains(&open) => loop {
                    let c = chars.next()?; // the line ended inside the string
                    if QUOTES.contains(&c) {
                        match chars.peek() {
                            Some(next) if QUOTES.contains(next) => {
                                let mut buf = [0u16; 2];
                                units.extend_from_slice(chars.next()?.encode_utf16(&mut buf));
                            }
                            _ => break,
                        }
                    } else {
                        let mut buf = [0u16; 2];
                        units.extend_from_slice(c.encode_utf16(&mut buf));
                    }
                },
                '[' => {
                    for want in "char]0x".chars() {
                        if chars.next()? != want {
                            return None;
                        }
                    }
                    let hex: String = (0..4).map_while(|_| chars.next()).collect();
                    if hex.len() != 4 {
                        return None;
                    }
                    units.push(u16::from_str_radix(&hex, 16).ok()?);
                }
                _ => return None,
            }
            match chars.next() {
                None => break,
                Some(' ') if chars.next()? == '+' && chars.next()? == ' ' => continue,
                Some(_) => return None,
            }
        }
        Some((name.to_owned(), String::from_utf16(&units).ok()?))
    }

    fn assert_exact(value: &str) {
        let expr = quote(value);
        assert!(
            expr.chars().all(|c| c == ' ' || c.is_ascii_graphic()),
            "{value:?} → {expr:?} is not printable ASCII"
        );
        let line = format!("$env:NATS_URL = {expr}");
        assert_eq!(
            assignment(&line),
            Some(("NATS_URL".to_owned(), value.to_owned())),
            "{value:?} → {line:?}"
        );
    }

    #[test]
    fn every_powershell_quote_character_stays_inside_the_value() {
        for q in QUOTES {
            for value in [
                q.to_string(),
                format!("{q}{q}"),
                format!("a{q}b"),
                format!("{q}; Start-Process calc; {q}"),
                format!("x'{q}'y"),
            ] {
                assert_exact(&value);
            }
        }
        // Typographic double quotes and other non-ASCII text arrive intact too.
        for value in ["“a”„b‟", "é", "日本", "😀", "a😀b😀"] {
            assert_exact(value);
        }
    }

    #[test]
    fn the_reviewed_attacks_are_plain_values() {
        let url = "wss://h’; Start-Process calc; ’";
        assert_eq!(
            quote(url),
            "'wss://h' + [char]0x2019 + '; Start-Process calc; ' + [char]0x2019"
        );
        assert_exact(url);
        let path = r"C:\Users\O’Brien\.config\acs\tenants\T\creds\bot.creds";
        assert_eq!(
            quote(path),
            r"'C:\Users\O' + [char]0x2019 + 'Brien\.config\acs\tenants\T\creds\bot.creds'"
        );
        assert_exact(path);
        // Quoting that only doubles the ASCII quote (as before this fix)
        // lets the URL end the string: the tokenizer model sees it too.
        let naive = format!("$env:NATS_URL = '{}'", url.replace('\'', "''"));
        assert_ne!(
            assignment(&naive),
            Some(("NATS_URL".to_owned(), url.to_owned()))
        );
    }

    #[test]
    fn ascii_values_read_as_before_and_edges_are_exact() {
        assert_eq!(quote("wss://hub.example:443"), "'wss://hub.example:443'");
        assert_eq!(quote(r"C:\it's $x `y`"), r"'C:\it''s $x `y`'");
        assert_eq!(quote(""), "''");
        // A value that starts with a [char] still begins with a string.
        assert_eq!(quote("’"), "'' + [char]0x2019");
        assert_eq!(quote("😀"), "'' + [char]0xD83D + [char]0xDE00");
        for value in [
            "",
            " ",
            "\n",
            "a\r\nb",
            "\t\0\u{7f}",
            "\u{85}\u{2028}",
            "''''",
        ] {
            assert_exact(value);
        }
    }

    #[test]
    fn random_values_are_exact_and_printable_ascii() {
        const ALPHABET: &[char] = &[
            '\'', '\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}', '"', '\u{201C}', '\u{201D}', '$',
            '`', ';', '|', '&', '(', ')', '{', '}', '#', '<', '>', ' ', '\n', '\r', '\t', '\0',
            '\u{7f}', '\u{85}', '\u{2028}', '\u{feff}', 'é', '😀', 'a', 'Z', '0', '\\', ':', '/',
            '.', '-', '+',
        ];
        let mut rng = StdRng::seed_from_u64(0x0AC5_E7E5);
        for _ in 0..20_000 {
            let len = rng.gen_range(0..24);
            let value: String = (0..len)
                .map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())])
                .collect();
            assert_exact(&value);
        }
    }
}
