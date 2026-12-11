use crate::error::{DbError, DbResult};

/// Part of a template string (used in lexer output)
#[derive(Debug, Clone, PartialEq)]
pub enum TemplatePart {
    /// Static text between interpolations
    Literal(String),
    /// Raw expression text inside ${...}
    Expression(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    // Keywords
    For,
    In,
    Filter,
    Sort,
    Limit,
    Return,
    Let,
    Asc,
    Desc,
    And,
    Or,
    Not,
    True,
    False,
    Null,
    Insert,
    Into,
    Update,
    Upsert,
    With,
    Recursive,
    Remove,
    Replace,

    // Aggregation keywords
    Collect,
    Aggregate,
    Count,
    Satisfies,

    // Graph traversal keywords
    Outbound,
    Inbound,
    Any,
    ShortestPath,
    Graph,
    To,

    // Window function keywords
    Over,      // OVER
    Partition, // PARTITION (BY is handled separately)

    // Stream Processing keywords
    Create,   // CREATE
    Stream,   // STREAM
    As,       // AS
    Window,   // WINDOW
    Tumbling, // TUMBLING
    Sliding,  // SLIDING
    Size,     // SIZE

    // Materialized View keywords
    Materialized, // MATERIALIZED
    View,         // VIEW
    Refresh,      // REFRESH

    // CASE expression keywords
    Case, // CASE
    When, // WHEN
    Then, // THEN
    Else, // ELSE
    End,  // END

    // JOIN keywords
    Join,  // JOIN
    Left,  // LEFT
    Right, // RIGHT
    Full,  // FULL
    Outer, // OUTER
    On,    // ON

    // Identifiers and literals
    Identifier(String),
    BindVar(String), // @variable for bind parameters
    Integer(i64),
    Float(f64),
    String(String),
    TemplateString(Vec<TemplatePart>), // $"..." with interpolation

    // Operators
    Equal,         // ==
    Assign,        // =
    NotEqual,      // !=
    LessThan,      // <
    LessThanEq,    // <=
    Spaceship,     // <=>
    GreaterThan,   // >
    GreaterThanEq, // >=
    Plus,          // +
    Minus,         // -
    Star,          // *
    Slash,         // /
    Percent,       // %
    Like,          // LIKE
    RegEx,         // =~
    NotRegEx,      // !~

    // Bitwise operators
    Ampersand,  // &
    Pipe,       // |
    Caret,      // ^
    Tilde,      // ~
    FuzzyEqual, // ~=
    LeftShift,  // <<
    RightShift, // >>

    // Pipeline operators
    PipeRight,    // |> (pipeline)
    Arrow,        // -> (lambda)
    NullCoalesce, // ?? (null coalescing)
    DoublePipe,   // || (logical OR, returns value)

    // Delimiters
    Dot,          // .
    DotDot,       // .. (range operator)
    Comma,        // ,
    LeftBrace,    // {
    RightBrace,   // }
    LeftBracket,  // [
    RightBracket, // ]
    LeftParen,    // (
    RightParen,   // )
    Colon,        // :
    Question,     // ?
    QuestionDot,  // ?. (optional chaining)

    // Special
    Eof,
}

pub struct Lexer {
    input: Vec<char>,
    position: usize,
    current_char: Option<char>,
    /// The text of the last token when it is a keyword, as written: a
    /// keyword is also a legal field name (`{on: 1}`, `d.order`), and the
    /// token alone does not say how it was spelled (`SORT` and `ORDER` are
    /// one token).
    word: Option<String>,
    /// Text after the header of a CREATE MATERIALIZED VIEW, for display only.
    pub(super) view_source: Option<String>,
}

impl Lexer {
    pub fn new(input: &str) -> Self {
        let chars: Vec<char> = input.chars().collect();
        let current_char = chars.first().copied();

        Self {
            input: chars,
            position: 0,
            current_char,
            word: None,
            view_source: None,
        }
    }

    fn advance(&mut self) {
        self.position += 1;
        self.current_char = self.input.get(self.position).copied();
    }

    /// Peek at the next character without consuming it
    fn peek_char(&self) -> Option<char> {
        self.input.get(self.position + 1).copied()
    }

    fn skip_whitespace(&mut self) {
        while let Some(ch) = self.current_char {
            if ch.is_whitespace() {
                self.advance();
            } else {
                break;
            }
        }
    }

    fn read_number(&mut self) -> DbResult<Token> {
        let mut num_str = String::new();
        let mut has_dot = false;

        while let Some(ch) = self.current_char {
            if ch.is_numeric() {
                num_str.push(ch);
                self.advance();
            } else if ch == '.' && !has_dot {
                // Check if this is a decimal point or start of range operator (..)
                let next = self.input.get(self.position + 1).copied();
                if next == Some('.') {
                    // This is a range operator (..), stop reading number
                    break;
                }
                // It's a decimal point
                has_dot = true;
                num_str.push(ch);
                self.advance();
            } else if (ch == 'e' || ch == 'E') && !num_str.is_empty() {
                // An exponent (`1e3`, `2.5E-4`, `6e+2`), as JSON and AQL
                // write one: only with a digit after the `e` and its sign,
                // so nothing that read before reads differently. Through
                // 3.3 `1e3` was refused (card #1176).
                let at = |k: usize| self.input.get(self.position + k).copied();
                let signed = matches!(at(1), Some('+') | Some('-'));
                let digit_at = if signed { 2 } else { 1 };
                if !at(digit_at).is_some_and(|c| c.is_ascii_digit()) {
                    break;
                }
                for _ in 0..digit_at {
                    num_str.push(self.current_char.unwrap_or('e'));
                    self.advance();
                }
                while let Some(d) = self.current_char.filter(char::is_ascii_digit) {
                    num_str.push(d);
                    self.advance();
                }
                has_dot = true;
                break;
            } else {
                break;
            }
        }

        if has_dot {
            num_str
                .parse::<f64>()
                .map(Token::Float)
                .map_err(|_| DbError::ParseError(format!("Invalid float number: {}", num_str)))
        } else {
            num_str
                .parse::<i64>()
                .map(Token::Integer)
                .map_err(|_| DbError::ParseError(format!("Invalid integer number: {}", num_str)))
        }
    }

    fn read_string(&mut self, quote: char) -> DbResult<Token> {
        self.advance(); // Skip opening quote

        let mut string = String::new();

        while let Some(ch) = self.current_char {
            if ch == quote {
                self.advance(); // Skip closing quote
                return Ok(Token::String(string));
            } else if ch == '\\' {
                self.advance();
                if let Some(escaped) = self.current_char {
                    string.push(match escaped {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        '\\' => '\\',
                        '"' => '"',
                        '\'' => '\'',
                        _ => escaped,
                    });
                    self.advance();
                }
            } else {
                string.push(ch);
                self.advance();
            }
        }

        Err(DbError::ParseError("Unterminated string".to_string()))
    }

    /// Read a template string: $"..." or $'...' with ${expression} interpolation
    fn read_template_string(&mut self, quote: char) -> DbResult<Token> {
        self.advance(); // skip $
        self.advance(); // skip opening quote

        let mut parts = Vec::new();
        let mut current_literal = String::new();

        while let Some(ch) = self.current_char {
            if ch == quote {
                // End of template
                if !current_literal.is_empty() {
                    parts.push(TemplatePart::Literal(current_literal));
                }
                self.advance();
                return Ok(Token::TemplateString(parts));
            } else if ch == '$' && self.peek_char() == Some('{') {
                // Start of interpolation
                if !current_literal.is_empty() {
                    parts.push(TemplatePart::Literal(current_literal));
                    current_literal = String::new();
                }
                self.advance(); // skip $
                self.advance(); // skip {

                // Read until matching }
                let expr = self.read_until_closing_brace()?;
                parts.push(TemplatePart::Expression(expr));
            } else if ch == '$' && self.peek_char() == Some('$') {
                // Escaped $$ -> $
                current_literal.push('$');
                self.advance();
                self.advance();
            } else if ch == '\\' {
                // Handle escapes
                self.advance();
                if let Some(escaped) = self.current_char {
                    current_literal.push(match escaped {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        '\\' => '\\',
                        '$' => '$',
                        '"' => '"',
                        '\'' => '\'',
                        _ => escaped,
                    });
                    self.advance();
                }
            } else {
                current_literal.push(ch);
                self.advance();
            }
        }

        Err(DbError::ParseError(
            "Unterminated template string".to_string(),
        ))
    }

    /// Read expression text inside ${...}, handling nested braces
    fn read_until_closing_brace(&mut self) -> DbResult<String> {
        let mut expr = String::new();
        let mut brace_depth = 1;

        while let Some(ch) = self.current_char {
            if ch == '{' {
                brace_depth += 1;
                expr.push(ch);
            } else if ch == '}' {
                brace_depth -= 1;
                if brace_depth == 0 {
                    self.advance();
                    return Ok(expr);
                }
                expr.push(ch);
            } else {
                expr.push(ch);
            }
            self.advance();
        }

        Err(DbError::ParseError(
            "Unterminated interpolation ${}".to_string(),
        ))
    }

    fn read_quoted_identifier(&mut self) -> DbResult<Token> {
        self.advance(); // Skip opening backtick

        let mut ident = String::new();

        while let Some(ch) = self.current_char {
            if ch == '`' {
                self.advance(); // Skip closing backtick
                return Ok(Token::Identifier(ident));
            }
            ident.push(ch);
            self.advance();
        }

        Err(DbError::ParseError(
            "Unterminated quoted identifier".to_string(),
        ))
    }

    fn read_identifier(&mut self) -> Token {
        let mut ident = String::new();

        while let Some(ch) = self.current_char {
            if ch.is_alphanumeric() || ch == '_' {
                ident.push(ch);
                self.advance();
            } else {
                break;
            }
        }

        // Check for keywords
        let token = match ident.to_uppercase().as_str() {
            "FOR" => Token::For,
            "IN" => Token::In,
            "FILTER" => Token::Filter,
            "SORT" | "ORDER" => Token::Sort,
            "LIMIT" => Token::Limit,
            "RETURN" => Token::Return,
            "LET" => Token::Let,
            "ASC" => Token::Asc,
            "DESC" => Token::Desc,
            "AND" => Token::And,
            "OR" => Token::Or,
            "NOT" => Token::Not,
            "LIKE" => Token::Like,
            "TRUE" => Token::True,
            "FALSE" => Token::False,
            "NULL" => Token::Null,
            "INSERT" => Token::Insert,
            "INTO" => Token::Into,
            "UPDATE" => Token::Update,
            "UPSERT" => Token::Upsert,
            "WITH" => Token::With,
            "RECURSIVE" => Token::Recursive,
            "REMOVE" => Token::Remove,
            "REPLACE" => Token::Replace,
            // Graph traversal keywords
            "OUTBOUND" => Token::Outbound,
            "INBOUND" => Token::Inbound,
            "ANY" => Token::Any,
            "SHORTEST_PATH" => Token::ShortestPath,
            "GRAPH" => Token::Graph,
            "TO" => Token::To,
            // Window function keywords
            "OVER" => Token::Over,
            "PARTITION" => Token::Partition,
            // CASE expression keywords
            "CASE" => Token::Case,
            "WHEN" => Token::When,
            "THEN" => Token::Then,
            "ELSE" => Token::Else,
            "END" => Token::End,
            // Aggregation keywords
            "COLLECT" => Token::Collect,
            "AGGREGATE" => Token::Aggregate,
            // Note: COUNT is NOT a keyword here - it's handled as a special identifier
            // in aggregate function parsing. This allows 'count' (lowercase) to be used
            // as a variable name while still recognizing COUNT() as a function call.
            "SATISFIES" => Token::Satisfies,

            // Stream Processing
            "CREATE" => Token::Create,
            "STREAM" => Token::Stream,
            "AS" => Token::As,
            "WINDOW" => Token::Window,
            "TUMBLING" => Token::Tumbling,
            "SLIDING" => Token::Sliding,
            "SIZE" => Token::Size,

            // Materialized View keywords
            "MATERIALIZED" => Token::Materialized,
            "VIEW" => Token::View,
            "REFRESH" => Token::Refresh,

            // JOIN keywords
            "JOIN" => Token::Join,
            "LEFT" => Token::Left,
            "RIGHT" => Token::Right,
            "FULL" => Token::Full,
            "OUTER" => Token::Outer,
            "ON" => Token::On,

            _ => return Token::Identifier(ident),
        };
        self.word = Some(ident);
        token
    }

    fn read_bind_var(&mut self) -> DbResult<Token> {
        self.advance(); // Skip '@'

        let mut name = String::new();

        while let Some(ch) = self.current_char {
            if ch.is_alphanumeric() || ch == '_' {
                name.push(ch);
                self.advance();
            } else {
                break;
            }
        }

        if name.is_empty() {
            return Err(DbError::ParseError(
                "Expected bind variable name after '@'".to_string(),
            ));
        }

        Ok(Token::BindVar(name))
    }

    pub fn next_token(&mut self) -> DbResult<Token> {
        self.skip_whitespace();

        let token = match self.current_char {
            None => Token::Eof,

            Some(ch) if ch.is_numeric() => {
                return self.read_number();
            }

            Some('$') if matches!(self.peek_char(), Some('"') | Some('\'')) => {
                return self.read_template_string(self.peek_char().unwrap_or('"'));
            }

            Some(q @ ('"' | '\'')) => {
                return self.read_string(q);
            }

            Some('`') => {
                return self.read_quoted_identifier();
            }

            Some(ch) if ch.is_alphabetic() || ch == '_' => {
                return Ok(self.read_identifier());
            }

            Some('@') => {
                return self.read_bind_var();
            }

            Some('=') => {
                self.advance();
                if self.current_char == Some('=') {
                    self.advance();
                    Token::Equal
                } else if self.current_char == Some('~') {
                    self.advance();
                    Token::RegEx
                } else {
                    Token::Assign
                }
            }

            Some('!') => {
                self.advance();
                if self.current_char == Some('=') {
                    self.advance();
                    Token::NotEqual
                } else if self.current_char == Some('~') {
                    self.advance();
                    Token::NotRegEx
                } else {
                    Token::Not
                }
            }

            Some('<') => {
                self.advance();
                if self.current_char == Some('=') {
                    self.advance();
                    if self.current_char == Some('>') {
                        self.advance();
                        Token::Spaceship
                    } else {
                        Token::LessThanEq
                    }
                } else if self.current_char == Some('<') {
                    self.advance();
                    Token::LeftShift
                } else {
                    Token::LessThan
                }
            }

            Some('>') => {
                self.advance();
                if self.current_char == Some('=') {
                    self.advance();
                    Token::GreaterThanEq
                } else if self.current_char == Some('>') {
                    self.advance();
                    Token::RightShift
                } else {
                    Token::GreaterThan
                }
            }

            Some('+') => {
                self.advance();
                Token::Plus
            }
            Some('-') => {
                self.advance();
                if self.current_char == Some('>') {
                    self.advance();
                    Token::Arrow
                } else if self.current_char == Some('-') {
                    // Comment: skip until end of line
                    self.advance();
                    while let Some(ch) = self.current_char {
                        if ch == '\n' {
                            self.advance();
                            break;
                        }
                        self.advance();
                    }
                    return self.next_token();
                } else {
                    Token::Minus
                }
            }
            Some('*') => {
                self.advance();
                Token::Star
            }
            Some('/') => {
                self.advance();
                Token::Slash
            }
            Some('%') => {
                self.advance();
                Token::Percent
            }
            Some('&') => {
                self.advance();
                if self.current_char == Some('&') {
                    self.advance();
                    // `&&` is a plain alias for `AND`, boolean result and all.
                    //
                    // Note the deliberate asymmetry with `||` below, which is
                    // its own token because it returns the *value* of whichever
                    // side it settles on (`null || "x"` is `"x"`, where
                    // `null OR "x"` is `true`). `&&` was chosen to mean `AND`
                    // rather than a value-returning mirror of `||`, so do not
                    // "fix" the pair by turning this into a DoubleAmpersand.
                    Token::And
                } else {
                    // Single `&` stays bitwise AND — `6 & 3` is 2.
                    Token::Ampersand
                }
            }
            Some('|') => {
                self.advance();
                if self.current_char == Some('>') {
                    self.advance();
                    Token::PipeRight
                } else if self.current_char == Some('|') {
                    self.advance();
                    Token::DoublePipe // || logical OR (returns falsy left or right value)
                } else {
                    Token::Pipe
                }
            }
            Some('^') => {
                self.advance();
                Token::Caret
            }
            Some('~') => {
                self.advance();
                if self.current_char == Some('=') {
                    self.advance();
                    Token::FuzzyEqual
                } else {
                    Token::Tilde
                }
            }
            Some('.') => {
                self.advance();
                if self.current_char == Some('.') {
                    self.advance();
                    Token::DotDot
                } else {
                    Token::Dot
                }
            }
            Some(',') => {
                self.advance();
                Token::Comma
            }
            Some('{') => {
                self.advance();
                Token::LeftBrace
            }
            Some('}') => {
                self.advance();
                Token::RightBrace
            }
            Some('[') => {
                self.advance();
                Token::LeftBracket
            }
            Some(']') => {
                self.advance();
                Token::RightBracket
            }
            Some('(') => {
                self.advance();
                Token::LeftParen
            }
            Some(')') => {
                self.advance();
                Token::RightParen
            }
            Some(':') => {
                self.advance();
                Token::Colon
            }
            Some('?') => {
                self.advance();
                if self.current_char == Some('?') {
                    self.advance();
                    Token::NullCoalesce
                } else if self.current_char == Some('.') {
                    self.advance();
                    Token::QuestionDot
                } else {
                    Token::Question
                }
            }

            Some(ch) => {
                return Err(DbError::ParseError(format!("Unexpected character: {}", ch)));
            }
        };

        Ok(token)
    }

    pub fn tokenize(&mut self) -> DbResult<Vec<Token>> {
        Ok(self.tokenize_with_words()?.0)
    }

    /// The tokens and, beside each keyword token, the word as it was
    /// written (`None` for every other token).
    pub fn tokenize_with_words(&mut self) -> DbResult<(Vec<Token>, Vec<Option<String>>)> {
        let mut tokens = Vec::new();
        let mut words = Vec::new();

        loop {
            self.word = None;
            let token = self.next_token()?;
            // Capture the source before whitespace and comments are discarded.
            // Only the AS in the header matters (the body can have its own AS).
            if token == Token::As
                && matches!(tokens.len(), 4 | 6)
                && tokens.starts_with(&[Token::Create, Token::Materialized, Token::View])
                && self.view_source.is_none()
            {
                let text: String = self.input[self.position..].iter().collect();
                self.view_source = Some(text.trim().to_owned());
            }
            words.push(self.word.take());
            if token == Token::Eof {
                tokens.push(token);
                break;
            }
            tokens.push(token);
        }

        Ok((tokens, words))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokenize(input: &str) -> Vec<Token> {
        Lexer::new(input).tokenize().unwrap()
    }

    #[test]
    fn test_keywords() {
        let tokens = tokenize("FOR IN FILTER SORT LIMIT RETURN LET ASC DESC");
        assert_eq!(tokens[0], Token::For);
        assert_eq!(tokens[1], Token::In);
        assert_eq!(tokens[2], Token::Filter);
        assert_eq!(tokens[3], Token::Sort);
        assert_eq!(tokens[4], Token::Limit);
        assert_eq!(tokens[5], Token::Return);
        assert_eq!(tokens[6], Token::Let);
        assert_eq!(tokens[7], Token::Asc);
        assert_eq!(tokens[8], Token::Desc);
    }

    #[test]
    fn test_keywords_case_insensitive() {
        assert_eq!(tokenize("for")[0], Token::For);
        assert_eq!(tokenize("FOR")[0], Token::For);
        assert_eq!(tokenize("For")[0], Token::For);
    }

    #[test]
    fn test_boolean_null() {
        assert_eq!(tokenize("TRUE")[0], Token::True);
        assert_eq!(tokenize("FALSE")[0], Token::False);
        assert_eq!(tokenize("NULL")[0], Token::Null);
    }

    #[test]
    fn test_logical_operators() {
        assert_eq!(tokenize("AND")[0], Token::And);
        assert_eq!(tokenize("OR")[0], Token::Or);
        assert_eq!(tokenize("NOT")[0], Token::Not);
    }

    #[test]
    fn double_ampersand_is_an_alias_for_and() {
        // `&&` used to lex as two Ampersand tokens, so `a && b` died in the
        // parser with "Unexpected token in expression: Ampersand".
        assert_eq!(tokenize("&&")[0], Token::And);
        assert_eq!(tokenize("a && b")[1], Token::And);
        assert_eq!(tokenize("a AND b")[1], Token::And);
    }

    #[test]
    fn single_ampersand_is_still_bitwise() {
        // The alias must not swallow the bitwise operator: `6 & 3` is 2.
        assert_eq!(tokenize("&")[0], Token::Ampersand);
        assert_eq!(tokenize("6 & 3")[1], Token::Ampersand);
        // Three in a row: `&&` then a bitwise `&`, not one long operator.
        let t = tokenize("a &&& b");
        assert_eq!(t[1], Token::And);
        assert_eq!(t[2], Token::Ampersand);
    }

    #[test]
    fn test_graph_keywords() {
        assert_eq!(tokenize("OUTBOUND")[0], Token::Outbound);
        assert_eq!(tokenize("INBOUND")[0], Token::Inbound);
        assert_eq!(tokenize("ANY")[0], Token::Any);
        assert_eq!(tokenize("GRAPH")[0], Token::Graph);
    }

    #[test]
    fn test_identifiers() {
        assert_eq!(tokenize("myVar")[0], Token::Identifier("myVar".to_string()));
        assert_eq!(
            tokenize("_private")[0],
            Token::Identifier("_private".to_string())
        );
        assert_eq!(
            tokenize("var123")[0],
            Token::Identifier("var123".to_string())
        );
    }

    #[test]
    fn test_quoted_identifier() {
        assert_eq!(
            tokenize("`my field`")[0],
            Token::Identifier("my field".to_string())
        );
    }

    #[test]
    fn test_bind_variables() {
        assert_eq!(tokenize("@name")[0], Token::BindVar("name".to_string()));
        assert_eq!(tokenize("@_id")[0], Token::BindVar("_id".to_string()));
        assert_eq!(tokenize("@var123")[0], Token::BindVar("var123".to_string()));
    }

    #[test]
    fn test_integers() {
        assert_eq!(tokenize("123")[0], Token::Integer(123));
        assert_eq!(tokenize("0")[0], Token::Integer(0));
        assert_eq!(tokenize("999999")[0], Token::Integer(999999));
    }

    #[test]
    fn test_floats() {
        assert_eq!(tokenize("3.125")[0], Token::Float(3.125));
        assert_eq!(tokenize("0.5")[0], Token::Float(0.5));
        assert_eq!(tokenize("100.0")[0], Token::Float(100.0));
    }

    /// Exponents, as JSON and AQL write them (card #1176), to the last bit;
    /// an `e` with no digit after it is left to what follows.
    #[test]
    fn test_exponents() {
        assert_eq!(tokenize("1e3")[0], Token::Float(1000.0));
        assert_eq!(tokenize("1.5E-3")[0], Token::Float(0.0015));
        assert_eq!(tokenize("2e+2")[0], Token::Float(200.0));
        assert_eq!(
            tokenize("1.6433118438340684e215")[0],
            Token::Float(1.6433118438340684e215)
        );
        assert_eq!(
            tokenize("2.2250738585072014e-308")[0],
            Token::Float(f64::MIN_POSITIVE)
        );
        // No digit after the `e`: the number ends before it.
        assert_eq!(tokenize("3e")[0], Token::Integer(3));
        assert_eq!(tokenize("3e-x")[0], Token::Integer(3));
        assert_eq!(tokenize("1..2e1")[0], Token::Integer(1));
    }

    #[test]
    fn test_strings() {
        assert_eq!(tokenize("\"hello\"")[0], Token::String("hello".to_string()));
        assert_eq!(tokenize("'world'")[0], Token::String("world".to_string()));
        assert_eq!(tokenize("\"\"")[0], Token::String("".to_string()));
    }

    #[test]
    fn test_string_escapes() {
        assert_eq!(
            tokenize("\"hello\\nworld\"")[0],
            Token::String("hello\nworld".to_string())
        );
        assert_eq!(
            tokenize("\"tab\\there\"")[0],
            Token::String("tab\there".to_string())
        );
        assert_eq!(
            tokenize("\"quote\\\"here\"")[0],
            Token::String("quote\"here".to_string())
        );
    }

    #[test]
    fn test_comparison_operators() {
        assert_eq!(tokenize("==")[0], Token::Equal);
        assert_eq!(tokenize("!=")[0], Token::NotEqual);
        assert_eq!(tokenize("<")[0], Token::LessThan);
        assert_eq!(tokenize("<=")[0], Token::LessThanEq);
        assert_eq!(tokenize(">")[0], Token::GreaterThan);
        assert_eq!(tokenize(">=")[0], Token::GreaterThanEq);
        assert_eq!(tokenize("=")[0], Token::Assign);
    }

    #[test]
    fn test_regex_operators() {
        assert_eq!(tokenize("=~")[0], Token::RegEx);
        assert_eq!(tokenize("!~")[0], Token::NotRegEx);
    }

    #[test]
    fn test_arithmetic_operators() {
        assert_eq!(tokenize("+")[0], Token::Plus);
        assert_eq!(tokenize("-")[0], Token::Minus);
        assert_eq!(tokenize("*")[0], Token::Star);
        assert_eq!(tokenize("/")[0], Token::Slash);
        assert_eq!(tokenize("%")[0], Token::Percent);
    }

    #[test]
    fn test_delimiters() {
        assert_eq!(tokenize(".")[0], Token::Dot);
        assert_eq!(tokenize("..")[0], Token::DotDot);
        assert_eq!(tokenize(",")[0], Token::Comma);
        assert_eq!(tokenize("{")[0], Token::LeftBrace);
        assert_eq!(tokenize("}")[0], Token::RightBrace);
        assert_eq!(tokenize("[")[0], Token::LeftBracket);
        assert_eq!(tokenize("]")[0], Token::RightBracket);
        assert_eq!(tokenize("(")[0], Token::LeftParen);
        assert_eq!(tokenize(")")[0], Token::RightParen);
        assert_eq!(tokenize(":")[0], Token::Colon);
        assert_eq!(tokenize("?")[0], Token::Question);
        assert_eq!(tokenize("??")[0], Token::NullCoalesce);
    }

    #[test]
    fn test_eof() {
        let tokens = tokenize("");
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0], Token::Eof);
    }

    #[test]
    fn test_whitespace_handling() {
        let tokens = tokenize("  FOR   IN  ");
        assert_eq!(tokens[0], Token::For);
        assert_eq!(tokens[1], Token::In);
    }

    #[test]
    fn test_complete_query() {
        let query = "FOR doc IN users FILTER doc.age > 18 RETURN doc";
        let tokens = tokenize(query);

        assert_eq!(tokens[0], Token::For);
        assert_eq!(tokens[1], Token::Identifier("doc".to_string()));
        assert_eq!(tokens[2], Token::In);
        assert_eq!(tokens[3], Token::Identifier("users".to_string()));
        assert_eq!(tokens[4], Token::Filter);
    }

    #[test]
    fn test_number_before_range() {
        // "1..10" should tokenize as Integer(1), DotDot, Integer(10)
        let tokens = tokenize("1..10");
        assert_eq!(tokens[0], Token::Integer(1));
        assert_eq!(tokens[1], Token::DotDot);
        assert_eq!(tokens[2], Token::Integer(10));
    }

    #[test]
    fn test_error_unterminated_string() {
        let result = Lexer::new("\"unterminated").tokenize();
        assert!(result.is_err());
    }

    #[test]
    fn test_error_empty_bind_var() {
        let result = Lexer::new("@").tokenize();
        assert!(result.is_err());
    }

    #[test]
    fn test_error_unexpected_char() {
        let result = Lexer::new("$").tokenize();
        assert!(result.is_err());
    }

    #[test]
    fn test_comment_single_line() {
        // Comment at end of line
        let tokens = tokenize("FOR doc -- this is a comment\nIN users");
        assert_eq!(tokens[0], Token::For);
        assert_eq!(tokens[1], Token::Identifier("doc".to_string()));
        assert_eq!(tokens[2], Token::In);
        assert_eq!(tokens[3], Token::Identifier("users".to_string()));
    }

    #[test]
    fn test_comment_at_start() {
        // Comment at start of query
        let tokens = tokenize("-- comment\nFOR doc IN users");
        assert_eq!(tokens[0], Token::For);
        assert_eq!(tokens[1], Token::Identifier("doc".to_string()));
    }

    #[test]
    fn test_comment_at_end() {
        // Comment at end of query (no newline after)
        let tokens = tokenize("RETURN 1 -- final comment");
        assert_eq!(tokens[0], Token::Return);
        assert_eq!(tokens[1], Token::Integer(1));
        assert_eq!(tokens[2], Token::Eof);
    }

    #[test]
    fn test_comment_full_line() {
        // Full line comment
        let tokens = tokenize("FOR doc IN users\n-- skip this line\nRETURN doc");
        assert_eq!(tokens[0], Token::For);
        assert_eq!(tokens[1], Token::Identifier("doc".to_string()));
        assert_eq!(tokens[2], Token::In);
        assert_eq!(tokens[3], Token::Identifier("users".to_string()));
        assert_eq!(tokens[4], Token::Return);
        assert_eq!(tokens[5], Token::Identifier("doc".to_string()));
    }

    #[test]
    fn test_comment_multiple() {
        // Multiple comments
        let tokens = tokenize("-- first\nFOR -- second\ndoc -- third\nIN users");
        assert_eq!(tokens[0], Token::For);
        assert_eq!(tokens[1], Token::Identifier("doc".to_string()));
        assert_eq!(tokens[2], Token::In);
        assert_eq!(tokens[3], Token::Identifier("users".to_string()));
    }

    #[test]
    fn test_minus_not_comment() {
        // Single minus should still work
        let tokens = tokenize("5 - 3");
        assert_eq!(tokens[0], Token::Integer(5));
        assert_eq!(tokens[1], Token::Minus);
        assert_eq!(tokens[2], Token::Integer(3));
    }

    #[test]
    fn test_arrow_not_comment() {
        // Arrow should still work
        let tokens = tokenize("x -> y");
        assert_eq!(tokens[0], Token::Identifier("x".to_string()));
        assert_eq!(tokens[1], Token::Arrow);
        assert_eq!(tokens[2], Token::Identifier("y".to_string()));
    }
}
