//! Clean-room lexer for the sandboxed AmericasM JS-subset runtime.

#![forbid(unsafe_code)]

#[derive(Clone, Debug, PartialEq)]
pub enum TokenKind {
    // Keywords
    Let,
    Const,
    Var,
    Function,
    Return,
    If,
    Else,
    While,
    For,
    Of,
    Break,
    Continue,
    True,
    False,
    Null,
    Undefined,
    Typeof,

    // Literals & Identifiers
    Ident(String),
    Int(i64),
    Float(f64),
    Str(String),

    // Punctuation
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Comma,
    Dot,
    Colon,
    Semicolon,
    Question,
    Arrow, // =>

    // Operators
    Assign,      // =
    PlusAssign,  // +=
    MinusAssign, // -=
    StarAssign,  // *=
    SlashAssign, // /=
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    PlusPlus,
    MinusMinus,
    Bang,
    EqEq,
    EqEqEq,
    BangEq,
    BangEqEq,
    Lt,
    Le,
    Gt,
    Ge,
    AndAnd,
    OrOr,

    Eof,
}

#[derive(Clone, Debug)]
pub struct Token {
    pub kind: TokenKind,
    pub line: usize,
}

pub fn tokenize(src: &str) -> Result<Vec<Token>, String> {
    let bytes = src.as_bytes();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut tokens = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut closed = false;
            while i + 1 < bytes.len() {
                if bytes[i] == b'\n' {
                    line += 1;
                }
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(format!("line {line}: unterminated block comment"));
            }
            continue;
        }

        // String literal ('...', "...", `...`)
        if b == b'"' || b == b'\'' || b == b'`' {
            let quote = b;
            i += 1;
            let mut out = String::new();
            let mut closed = false;
            while i < bytes.len() {
                let c = src[i..].chars().next().unwrap();
                i += c.len_utf8();
                if c as u32 == quote as u32 {
                    closed = true;
                    break;
                }
                if c == '\n' {
                    if quote == b'`' {
                        line += 1;
                        out.push('\n');
                        continue;
                    }
                    return Err(format!("line {line}: unterminated string literal"));
                }
                if c == '\\' {
                    let Some(esc) = src[i..].chars().next() else {
                        return Err(format!("line {line}: unterminated string escape"));
                    };
                    i += esc.len_utf8();
                    match esc {
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        '\\' => out.push('\\'),
                        '"' => out.push('"'),
                        '\'' => out.push('\''),
                        '`' => out.push('`'),
                        '0' => out.push('\0'),
                        other => out.push(other),
                    }
                } else {
                    out.push(c);
                }
            }
            if !closed {
                return Err(format!("line {line}: unterminated string literal"));
            }
            tokens.push(Token {
                kind: TokenKind::Str(out),
                line,
            });
            continue;
        }

        // Number literal
        if b.is_ascii_digit() {
            let start = i;
            let mut is_float = false;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i < bytes.len()
                && bytes[i] == b'.'
                && bytes.get(i + 1).is_some_and(|d| d.is_ascii_digit())
            {
                is_float = true;
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            let lexeme = &src[start..i];
            if is_float {
                let v: f64 = lexeme
                    .parse()
                    .map_err(|_| format!("line {line}: invalid float '{lexeme}'"))?;
                tokens.push(Token {
                    kind: TokenKind::Float(v),
                    line,
                });
            } else {
                let v: i64 = lexeme
                    .parse()
                    .map_err(|_| format!("line {line}: invalid integer '{lexeme}'"))?;
                tokens.push(Token {
                    kind: TokenKind::Int(v),
                    line,
                });
            }
            continue;
        }

        // Identifier / keyword
        if b.is_ascii_alphabetic() || b == b'_' || b == b'$' {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            let ident = &src[start..i];
            let kind = match ident {
                "let" => TokenKind::Let,
                "const" => TokenKind::Const,
                "var" => TokenKind::Var,
                "function" => TokenKind::Function,
                "return" => TokenKind::Return,
                "if" => TokenKind::If,
                "else" => TokenKind::Else,
                "while" => TokenKind::While,
                "for" => TokenKind::For,
                "of" => TokenKind::Of,
                "break" => TokenKind::Break,
                "continue" => TokenKind::Continue,
                "true" => TokenKind::True,
                "false" => TokenKind::False,
                "null" => TokenKind::Null,
                "undefined" => TokenKind::Undefined,
                "typeof" => TokenKind::Typeof,
                _ => TokenKind::Ident(ident.to_owned()),
            };
            tokens.push(Token { kind, line });
            continue;
        }

        // 3-char & 2-char operators
        let next = bytes.get(i + 1).copied();
        let next2 = bytes.get(i + 2).copied();
        let kind = match (b, next, next2) {
            (b'=', Some(b'='), Some(b'=')) => {
                i += 3;
                TokenKind::EqEqEq
            }
            (b'!', Some(b'='), Some(b'=')) => {
                i += 3;
                TokenKind::BangEqEq
            }
            (b'=', Some(b'>'), _) => {
                i += 2;
                TokenKind::Arrow
            }
            (b'=', Some(b'='), _) => {
                i += 2;
                TokenKind::EqEq
            }
            (b'!', Some(b'='), _) => {
                i += 2;
                TokenKind::BangEq
            }
            (b'<', Some(b'='), _) => {
                i += 2;
                TokenKind::Le
            }
            (b'>', Some(b'='), _) => {
                i += 2;
                TokenKind::Ge
            }
            (b'&', Some(b'&'), _) => {
                i += 2;
                TokenKind::AndAnd
            }
            (b'|', Some(b'|'), _) => {
                i += 2;
                TokenKind::OrOr
            }
            (b'+', Some(b'+'), _) => {
                i += 2;
                TokenKind::PlusPlus
            }
            (b'-', Some(b'-'), _) => {
                i += 2;
                TokenKind::MinusMinus
            }
            (b'+', Some(b'='), _) => {
                i += 2;
                TokenKind::PlusAssign
            }
            (b'-', Some(b'='), _) => {
                i += 2;
                TokenKind::MinusAssign
            }
            (b'*', Some(b'='), _) => {
                i += 2;
                TokenKind::StarAssign
            }
            (b'/', Some(b'='), _) => {
                i += 2;
                TokenKind::SlashAssign
            }
            (b'(', _, _) => {
                i += 1;
                TokenKind::LParen
            }
            (b')', _, _) => {
                i += 1;
                TokenKind::RParen
            }
            (b'{', _, _) => {
                i += 1;
                TokenKind::LBrace
            }
            (b'}', _, _) => {
                i += 1;
                TokenKind::RBrace
            }
            (b'[', _, _) => {
                i += 1;
                TokenKind::LBracket
            }
            (b']', _, _) => {
                i += 1;
                TokenKind::RBracket
            }
            (b',', _, _) => {
                i += 1;
                TokenKind::Comma
            }
            (b'.', _, _) => {
                i += 1;
                TokenKind::Dot
            }
            (b':', _, _) => {
                i += 1;
                TokenKind::Colon
            }
            (b';', _, _) => {
                i += 1;
                TokenKind::Semicolon
            }
            (b'?', _, _) => {
                i += 1;
                TokenKind::Question
            }
            (b'=', _, _) => {
                i += 1;
                TokenKind::Assign
            }
            (b'+', _, _) => {
                i += 1;
                TokenKind::Plus
            }
            (b'-', _, _) => {
                i += 1;
                TokenKind::Minus
            }
            (b'*', _, _) => {
                i += 1;
                TokenKind::Star
            }
            (b'/', _, _) => {
                i += 1;
                TokenKind::Slash
            }
            (b'%', _, _) => {
                i += 1;
                TokenKind::Percent
            }
            (b'!', _, _) => {
                i += 1;
                TokenKind::Bang
            }
            (b'<', _, _) => {
                i += 1;
                TokenKind::Lt
            }
            (b'>', _, _) => {
                i += 1;
                TokenKind::Gt
            }
            _ => {
                return Err(format!(
                    "line {line}: unexpected character '{}'",
                    b as char
                ));
            }
        };
        tokens.push(Token { kind, line });
    }

    tokens.push(Token {
        kind: TokenKind::Eof,
        line,
    });
    Ok(tokens)
}
