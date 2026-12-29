#[allow(unused_imports)]
use super::*;

/// How Linux speech is invoked: `--` always precedes the text so a reply that
/// starts with `-` cannot become an option, Chinese text gets a Chinese voice on
/// espeak, and `spd-say` is told to wait so that a later cancel interrupts it
/// (`-C`) instead of only killing the client process. Shared by the daemon's
/// reply speaker and the tests so both spell the invocation the same way.
pub(crate) mod tts {
    #[derive(Debug)]
    pub(crate) struct TtsCommand {
        pub program: &'static str,
        pub args: Vec<std::ffi::OsString>,
    }

    /// `spd-say -C`: stops whatever the speech daemon is still saying.
    pub(crate) fn tts_cancel_command() -> Option<TtsCommand> {
        which_tts("spd-say").then(|| TtsCommand {
            program: "spd-say",
            args: vec!["-C".into()],
        })
    }

    /// The first Linux synthesizer that is installed, with `text` as its last argument.
    pub(crate) fn tts_command_for(text: &str) -> Option<TtsCommand> {
        let program = ["spd-say", "espeak-ng", "espeak"]
            .into_iter()
            .find(|bin| which_tts(bin))?;
        Some(TtsCommand {
            program,
            args: tts_args_for(program, text),
        })
    }

    /// The arguments for `program` and `text`: `-w` so spd-say waits (and `-C` can
    /// interrupt it), `-v zh` for Chinese text on espeak, `--`, then the spoken text.
    pub(crate) fn tts_args_for(program: &str, text: &str) -> Vec<std::ffi::OsString> {
        let mut args: Vec<std::ffi::OsString> = Vec::new();
        if program == "spd-say" {
            args.push("-w".into());
        } else if text.chars().any(is_cjk_char) {
            args.extend(["-v".into(), "zh".into()]);
        }
        args.push("--".into());
        args.push(speech_safe(text).into());
        args
    }

    pub(crate) fn which_tts(bin: &str) -> bool {
        std::env::var_os("PATH")
            .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(bin).is_file()))
    }

    pub(crate) fn is_cjk_char(c: char) -> bool {
        matches!(c as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF | 0x3040..=0x30FF)
    }

    /// Spoken text with option-looking and shell-looking tokens removed, so a reply
    /// quoting a command line is read as words, never as flags for the synthesizer.
    pub(crate) fn speech_safe(text: &str) -> String {
        text.split_whitespace()
            .filter(|word| {
                let flags_only = word.starts_with('-')
                    && word.trim_start_matches('-').chars().all(|c| c.is_ascii_alphanumeric());
                !flags_only
                    && !word.contains(['$', '`', ';', '&', '|'])
                    && !word.starts_with('(')
                    && !word.ends_with(')')
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}
