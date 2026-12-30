//! POSIX shell command encoding at explicit subprocess boundaries.

/// Quote one argument so a POSIX shell receives its bytes as one word.
#[must_use]
pub fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Join an argument vector for APIs, such as tmux, that accept shell text.
#[must_use]
pub fn join(arguments: &[String]) -> String {
    arguments
        .iter()
        .map(|argument| quote(argument))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Preserve literal text across tmux's format-expansion layer.
///
/// Commands such as `run-shell` expand tmux formats before invoking the user's
/// shell, even when a `#` appears inside shell quotes. Doubling the marker is
/// tmux's literal encoding and prevents paths from becoming format or command
/// substitutions before ordinary shell quoting gets a chance to protect them.
#[must_use]
pub fn escape_tmux_format(value: &str) -> String {
    value.replace('#', "##")
}

/// Text for `display-message`, which also expands `strftime` sequences.
///
/// A message is one line, so a control character in a file name is shown as
/// the replacement character.
#[must_use]
pub fn escape_tmux_message(value: &str) -> String {
    tmux_argument(&escape_tmux_format(&printable(value)).replace('%', "%%"))
}

/// One argument of a tmux command. It keeps a `;` at its end.
#[must_use]
pub fn tmux_argument(value: &str) -> String {
    value
        .strip_suffix(';')
        .map_or_else(|| value.to_owned(), |start| format!("{start}\\;"))
}

/// A tmux format for one field of a row: the value if it is text on one line
/// without `|`, else nothing.
#[must_use]
pub fn tmux_field(variable: &str) -> String {
    format!("#{{?#{{m/r:^[^[:cntrl:]|]*$,#{{{variable}}}}},#{{{variable}}},}}")
}

/// Show every control character as the replacement character.
#[must_use]
pub fn printable(value: &str) -> String {
    value.replace(char::is_control, "\u{fffd}")
}

#[cfg(test)]
mod tests {
    use super::{escape_tmux_format, escape_tmux_message, quote};

    #[test]
    fn quote_preserves_spaces_and_apostrophes() {
        assert_eq!(quote("a b's"), "'a b'\\''s'");
        assert_eq!(quote(""), "''");
    }

    #[test]
    fn tmux_format_escape_blocks_interpolation_and_command_substitution() {
        assert_eq!(
            escape_tmux_format("/tmp/#{session_name}/#(printf unsafe)"),
            "/tmp/##{session_name}/##(printf unsafe)"
        );
    }

    #[test]
    fn tmux_message_shows_a_name_as_it_is() {
        assert_eq!(escape_tmux_message("a #S 100%\tb"), "a ##S 100%%\u{fffd}b");
        assert_eq!(escape_tmux_message("a;b;"), "a;b\\;");
    }
}
