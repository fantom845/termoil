use regex::Regex;

pub struct Watchdog {
    patterns: Vec<Regex>,
    prompt_patterns: Vec<Regex>,
}

impl Watchdog {
    pub fn new() -> Self {
        let pattern_strs = [
            r"(?i)[\[(]\s*y(es)?\s*/\s*n(o)?\b",
            r"(?i)password:",
            r"(?i)allow\?",
            r"(?i)proceed\?",
            r"(?i)continue\?",
            r"(?i)do you want to",
            r"(?i)would you like to",
            r"(?i)\benter\b.{0,12}\b(select|confirm|continue)\b",
            r"(?i)\besc\b.{0,6}\b(cancel|exit|go back|close)\b",
            r"(?m)^\s*[❯›>]\s*\d+\.\s",
        ];

        let prompt_strs = [
            r"^\s*[\$%#>]\s*$",
            r"➜\s+\S",
            r"\$\s*$",
            r"%\s*$",
            r"^\s*\w+@",
        ];

        Self {
            patterns: pattern_strs
                .iter()
                .filter_map(|p| Regex::new(p).ok())
                .collect(),
            prompt_patterns: prompt_strs
                .iter()
                .filter_map(|p| Regex::new(p).ok())
                .collect(),
        }
    }

    pub fn needs_attention(&self, cursor_line: &str, nearby_text: &str) -> bool {
        if self.is_shell_prompt(cursor_line) {
            return false;
        }
        self.patterns.iter().any(|re| re.is_match(nearby_text))
    }

    fn is_shell_prompt(&self, line: &str) -> bool {
        let trimmed = line.trim();
        !trimmed.is_empty() && self.prompt_patterns.iter().any(|re| re.is_match(trimmed))
    }
}

#[cfg(test)]
mod tests {
    use super::Watchdog;

    #[test]
    fn detects_agent_prompts() {
        let dog = Watchdog::new();
        let prompts = [
            "Do you want to proceed?",
            "Overwrite file? [y/N]",
            "Continue? (y/n)",
            "Password:",
            "Allow?",
            "Are you sure you want to continue connecting (yes/no/[fingerprint])?",
            "Apply changes? [yes/no]",
            " Esc to cancel · Tab to amend",
            "  Trust this folder?\n  ↑↓ navigate · Enter select · Esc exit\n\n   ❯ Trust and continue\n     Exit",
            "› 1. Update now\n  2. Skip\n\n  Press enter to continue",
            "  Press t to trust all; enter to review hooks; esc to close",
            " Do you want to make this edit?\n ❯ 1. Yes\n   2. No",
            "Would you like to run the following command?",
        ];
        for prompt in prompts {
            assert!(dog.needs_attention("", prompt), "missed: {prompt}");
        }
    }

    #[test]
    fn ignores_normal_output() {
        let dog = Watchdog::new();
        assert!(!dog.needs_attention("", "Compiling termoil v0.1.2\nFinished"));
        assert!(!dog.needs_attention(
            "",
            "Are you sure this is the right file? I checked it twice."
        ));
        let claude_idle = "────────\n❯ Try \"how do I log an error?\"\n────────\n  ⏵⏵ auto mode on (shift+tab to cycle)";
        assert!(!dog.needs_attention("", claude_idle));
        assert!(!dog.needs_attention("", "✻ Thinking… (12s · esc to interrupt)"));
    }

    #[test]
    fn shell_prompt_on_cursor_line_suppresses() {
        let dog = Watchdog::new();
        let old_output = "Do you want to proceed? [y/n] y\n";
        for prompt in ["$ ", "% ", "user@host:~$ ", "➜  termoil git:(main)"] {
            assert!(
                !dog.needs_attention(prompt, old_output),
                "prompt {prompt:?}"
            );
        }
    }
}
