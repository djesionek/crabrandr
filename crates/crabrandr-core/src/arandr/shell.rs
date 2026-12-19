//! Just enough POSIX shell lexing to find the commands of a script and their words.

use std::iter::Peekable;
use std::str::Chars;

use super::ImportWarning;

/// One word of a command, with the line it starts on (1-based).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Word {
    pub text: String,
    pub line: usize,
}

/// A simple command: its words, never empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Command {
    pub words: Vec<Word>,
    /// An unterminated quote swallowed the rest of the script into this command, so it
    /// may be incomplete.
    pub truncated: bool,
}

/// Splits `text` into commands at unquoted newlines, `;`, `&` and `|`. Handles single and
/// double quotes, backslash escapes, `\`-newline continuations and `#` comments.
pub(super) fn split_commands(text: &str) -> (Vec<Command>, Vec<ImportWarning>) {
    let mut lexer = Lexer {
        chars: text.chars().peekable(),
        line: 1,
        current: None,
        words: Vec::new(),
        truncated: false,
        commands: Vec::new(),
        warnings: Vec::new(),
    };
    lexer.run();
    (lexer.commands, lexer.warnings)
}

struct Lexer<'a> {
    chars: Peekable<Chars<'a>>,
    line: usize,
    /// The word being built; it exists even when empty (`''`).
    current: Option<Word>,
    words: Vec<Word>,
    truncated: bool,
    commands: Vec<Command>,
    warnings: Vec<ImportWarning>,
}

impl Lexer<'_> {
    fn run(&mut self) {
        while let Some(c) = self.chars.next() {
            match c {
                '\n' => {
                    self.end_command();
                    self.line += 1;
                }
                ';' | '&' | '|' => self.end_command(),
                ' ' | '\t' | '\r' => self.end_word(),
                '#' if self.current.is_none() => {
                    while self.chars.next_if(|&n| n != '\n').is_some() {}
                }
                '\\' => match self.chars.next() {
                    Some('\n') => self.line += 1,
                    Some('\r') if self.chars.next_if_eq(&'\n').is_some() => self.line += 1,
                    Some(escaped) => self.push(escaped),
                    None => {}
                },
                '\'' => self.single_quoted(),
                '"' => self.double_quoted(),
                other => self.push(other),
            }
        }
        self.end_command();
    }

    fn push(&mut self, c: char) {
        let line = self.line;
        self.current
            .get_or_insert_with(|| Word {
                text: String::new(),
                line,
            })
            .text
            .push(c);
    }

    /// Makes sure a word exists, so `''` is an empty word rather than nothing.
    fn open_word(&mut self) {
        let line = self.line;
        self.current.get_or_insert_with(|| Word {
            text: String::new(),
            line,
        });
    }

    fn end_word(&mut self) {
        self.words.extend(self.current.take());
    }

    fn end_command(&mut self) {
        self.end_word();
        if !self.words.is_empty() {
            self.commands.push(Command {
                words: std::mem::take(&mut self.words),
                truncated: std::mem::take(&mut self.truncated),
            });
        }
    }

    fn single_quoted(&mut self) {
        let start = self.line;
        self.open_word();
        loop {
            match self.chars.next() {
                Some('\'') => return,
                Some(c) => self.quoted_char(c),
                None => return self.unterminated(start, '\''),
            }
        }
    }

    fn double_quoted(&mut self) {
        let start = self.line;
        self.open_word();
        loop {
            match self.chars.next() {
                Some('"') => return,
                Some('\\') => match self.chars.next() {
                    Some('\n') => self.line += 1,
                    Some(e @ ('"' | '\\' | '$' | '`')) => self.push(e),
                    Some(other) => {
                        self.push('\\');
                        self.quoted_char(other);
                    }
                    None => return self.unterminated(start, '"'),
                },
                Some(c) => self.quoted_char(c),
                None => return self.unterminated(start, '"'),
            }
        }
    }

    fn quoted_char(&mut self, c: char) {
        if c == '\n' {
            self.line += 1;
        }
        self.push(c);
    }

    fn unterminated(&mut self, line: usize, quote: char) {
        self.truncated = true;
        self.warnings.push(ImportWarning {
            line,
            message: format!(
                "unterminated {quote} quote; the rest of the script is part of one word"
            ),
        });
    }
}
