//! Tokenizer and recursive-descent parser for arithmetic expressions.
//!
//! Grammar (lowest to highest precedence):
//!
//! ```text
//! expression     := additive
//! additive       := multiplicative (("+" | "-") multiplicative)*
//! multiplicative := unary (("*" | "/" | "%") unary)*
//! unary          := ("-" | "+") unary | power
//! power          := primary ("^" unary)?          // right-associative
//! primary        := NUMBER | JSONPATH | CONSTANT | FUNCTION "(" args ")" | "(" expression ")"
//! args           := expression ("," expression)*
//! ```
//!
//! `-2 ^ 2` evaluates to `-4` and `2 ^ 3 ^ 2` to `512`, as in mathematics.

use crate::error::ExpressionError;

/// Maximum nesting depth accepted by the parser (guards against stack overflow).
const MAX_DEPTH: usize = 128;

/// Binary operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Pow,
}

/// Built-in functions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Function {
    Abs,
    Ceil,
    Floor,
    Round,
    Trunc,
    Sqrt,
    Exp,
    Ln,
    Log,
    Log10,
    Log2,
    Sin,
    Cos,
    Tan,
    Asin,
    Acos,
    Atan,
    Atan2,
    Min,
    Max,
    Pow,
}

impl Function {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "abs" => Self::Abs,
            "ceil" => Self::Ceil,
            "floor" => Self::Floor,
            "round" => Self::Round,
            "trunc" => Self::Trunc,
            "sqrt" => Self::Sqrt,
            "exp" => Self::Exp,
            "ln" => Self::Ln,
            "log" => Self::Log,
            "log10" => Self::Log10,
            "log2" => Self::Log2,
            "sin" => Self::Sin,
            "cos" => Self::Cos,
            "tan" => Self::Tan,
            "asin" => Self::Asin,
            "acos" => Self::Acos,
            "atan" => Self::Atan,
            "atan2" => Self::Atan2,
            "min" => Self::Min,
            "max" => Self::Max,
            "pow" => Self::Pow,
            _ => return None,
        })
    }

    /// Accepted number of arguments as `(min, max)`; `None` means unbounded.
    const fn arity(self) -> (usize, Option<usize>) {
        match self {
            Self::Round | Self::Log => (1, Some(2)),
            Self::Atan2 | Self::Pow => (2, Some(2)),
            Self::Min | Self::Max => (1, None),
            _ => (1, Some(1)),
        }
    }
}

/// Expression syntax tree.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Node {
    Number(f64),
    /// Index into the expression's list of JSONPath variables.
    Variable(usize),
    Neg(Box<Node>),
    Binary(BinaryOp, Box<Node>, Box<Node>),
    Call(Function, Vec<Node>),
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Number(f64),
    JsonPath(String),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Caret,
    LParen,
    RParen,
    Comma,
}

/// Split the expression text into tokens.
fn tokenize(text: &str) -> Result<Vec<Token>, ExpressionError> {
    let chars: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;

    while let Some(&c) = chars.get(i) {
        match c {
            c if c.is_whitespace() => i += 1,
            '+' => {
                tokens.push(Token::Plus);
                i += 1;
            }
            '-' => {
                tokens.push(Token::Minus);
                i += 1;
            }
            '*' => {
                tokens.push(Token::Star);
                i += 1;
            }
            '/' => {
                tokens.push(Token::Slash);
                i += 1;
            }
            '%' => {
                tokens.push(Token::Percent);
                i += 1;
            }
            '^' => {
                tokens.push(Token::Caret);
                i += 1;
            }
            '(' => {
                tokens.push(Token::LParen);
                i += 1;
            }
            ')' => {
                tokens.push(Token::RParen);
                i += 1;
            }
            ',' => {
                tokens.push(Token::Comma);
                i += 1;
            }
            '$' => {
                let (path, next) = scan_jsonpath(&chars, i)?;
                tokens.push(Token::JsonPath(path));
                i = next;
            }
            c if c.is_ascii_digit() || c == '.' => {
                let (number, next) = scan_number(&chars, i)?;
                tokens.push(Token::Number(number));
                i = next;
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let start = i;
                while chars
                    .get(i)
                    .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
                {
                    i += 1;
                }
                tokens.push(Token::Ident(chars[start..i].iter().collect()));
            }
            other => {
                return Err(ExpressionError::Parse(format!(
                    "unexpected character '{other}'"
                )));
            }
        }
    }

    Ok(tokens)
}

/// Scan a decimal number with optional fraction and exponent.
fn scan_number(chars: &[char], start: usize) -> Result<(f64, usize), ExpressionError> {
    let mut i = start;
    while chars
        .get(i)
        .is_some_and(|c| c.is_ascii_digit() || *c == '.')
    {
        i += 1;
    }
    // Exponent part: e10, E-5, e+3
    if chars.get(i).is_some_and(|c| *c == 'e' || *c == 'E') {
        let mut j = i + 1;
        if chars.get(j).is_some_and(|c| *c == '+' || *c == '-') {
            j += 1;
        }
        if chars.get(j).is_some_and(char::is_ascii_digit) {
            while chars.get(j).is_some_and(char::is_ascii_digit) {
                j += 1;
            }
            i = j;
        }
    }
    let literal: String = chars[start..i].iter().collect();
    literal
        .parse::<f64>()
        .map(|n| (n, i))
        .map_err(|_| ExpressionError::Parse(format!("invalid number '{literal}'")))
}

/// Scan a JSONPath reference such as `$.payload.temp`, `$.topic[1]`,
/// `$.payload['pm2.5']` or `$..value`.
fn scan_jsonpath(chars: &[char], start: usize) -> Result<(String, usize), ExpressionError> {
    let is_name_char = |c: char| c.is_alphanumeric() || c == '_';
    let mut i = start + 1; // skip '$'

    loop {
        match chars.get(i) {
            Some('.') => {
                i += 1;
                if chars.get(i) == Some(&'.') {
                    i += 1; // descendant segment `..`
                }
                if chars.get(i) == Some(&'*') {
                    i += 1;
                } else {
                    while chars.get(i).is_some_and(|c| is_name_char(*c)) {
                        i += 1;
                    }
                }
            }
            Some('[') => i = scan_bracket(chars, i)?,
            _ => break,
        }
    }

    let path: String = chars[start..i].iter().collect();
    jsonpath_rust::parser::parse_json_path(&path)
        .map_err(|e| ExpressionError::Parse(format!("invalid JSONPath '{path}': {e}")))?;
    Ok((path, i))
}

/// Scan a bracketed JSONPath segment, honouring quotes and nested brackets.
/// Returns the index just past the closing bracket.
fn scan_bracket(chars: &[char], start: usize) -> Result<usize, ExpressionError> {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut i = start;

    while let Some(&c) = chars.get(i) {
        if let Some(q) = quote {
            if c == '\\' {
                i += 1; // skip escaped character
            } else if c == q {
                quote = None;
            }
        } else {
            match c {
                '\'' | '"' => quote = Some(c),
                '[' => depth += 1,
                ']' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Ok(i + 1);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }

    Err(ExpressionError::Parse(
        "unterminated '[' in JSONPath".to_string(),
    ))
}

/// Parsed expression: syntax tree plus the JSONPath variables it references.
pub(super) struct Parsed {
    pub root: Node,
    pub variables: Vec<String>,
}

/// Parse expression text (without the leading `=`).
pub(super) fn parse(text: &str) -> Result<Parsed, ExpressionError> {
    let tokens = tokenize(text)?;
    if tokens.is_empty() {
        return Err(ExpressionError::Parse("empty expression".to_string()));
    }

    let mut parser = Parser {
        tokens,
        pos: 0,
        depth: 0,
        variables: Vec::new(),
    };
    let root = parser.expression()?;

    if let Some(token) = parser.peek() {
        return Err(ExpressionError::Parse(format!(
            "unexpected {} after end of expression",
            describe(token)
        )));
    }

    Ok(Parsed {
        root,
        variables: parser.variables,
    })
}

fn describe(token: &Token) -> String {
    match token {
        Token::Number(n) => format!("number {n}"),
        Token::JsonPath(p) => format!("JSONPath {p}"),
        Token::Ident(name) => format!("identifier '{name}'"),
        Token::Plus => "'+'".to_string(),
        Token::Minus => "'-'".to_string(),
        Token::Star => "'*'".to_string(),
        Token::Slash => "'/'".to_string(),
        Token::Percent => "'%'".to_string(),
        Token::Caret => "'^'".to_string(),
        Token::LParen => "'('".to_string(),
        Token::RParen => "')'".to_string(),
        Token::Comma => "','".to_string(),
    }
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    depth: usize,
    variables: Vec<String>,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.pos).cloned();
        if token.is_some() {
            self.pos += 1;
        }
        token
    }

    fn expect(&mut self, expected: &Token) -> Result<(), ExpressionError> {
        match self.next() {
            Some(ref token) if token == expected => Ok(()),
            Some(token) => Err(ExpressionError::Parse(format!(
                "expected {}, found {}",
                describe(expected),
                describe(&token)
            ))),
            None => Err(ExpressionError::Parse(format!(
                "expected {}, found end of expression",
                describe(expected)
            ))),
        }
    }

    fn enter(&mut self) -> Result<(), ExpressionError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(ExpressionError::Parse(
                "expression is nested too deeply".to_string(),
            ));
        }
        Ok(())
    }

    fn expression(&mut self) -> Result<Node, ExpressionError> {
        self.enter()?;
        let mut node = self.multiplicative()?;
        loop {
            let op = match self.peek() {
                Some(Token::Plus) => BinaryOp::Add,
                Some(Token::Minus) => BinaryOp::Sub,
                _ => break,
            };
            self.pos += 1;
            let rhs = self.multiplicative()?;
            node = Node::Binary(op, Box::new(node), Box::new(rhs));
        }
        self.depth -= 1;
        Ok(node)
    }

    fn multiplicative(&mut self) -> Result<Node, ExpressionError> {
        let mut node = self.unary()?;
        loop {
            let op = match self.peek() {
                Some(Token::Star) => BinaryOp::Mul,
                Some(Token::Slash) => BinaryOp::Div,
                Some(Token::Percent) => BinaryOp::Rem,
                _ => break,
            };
            self.pos += 1;
            let rhs = self.unary()?;
            node = Node::Binary(op, Box::new(node), Box::new(rhs));
        }
        Ok(node)
    }

    fn unary(&mut self) -> Result<Node, ExpressionError> {
        self.enter()?;
        let node = match self.peek() {
            Some(Token::Minus) => {
                self.pos += 1;
                Node::Neg(Box::new(self.unary()?))
            }
            Some(Token::Plus) => {
                self.pos += 1;
                self.unary()?
            }
            _ => self.power()?,
        };
        self.depth -= 1;
        Ok(node)
    }

    fn power(&mut self) -> Result<Node, ExpressionError> {
        let base = self.primary()?;
        if self.peek() == Some(&Token::Caret) {
            self.pos += 1;
            // Right-associative; the exponent may carry its own sign (2 ^ -1).
            let exponent = self.unary()?;
            return Ok(Node::Binary(
                BinaryOp::Pow,
                Box::new(base),
                Box::new(exponent),
            ));
        }
        Ok(base)
    }

    fn primary(&mut self) -> Result<Node, ExpressionError> {
        match self.next() {
            Some(Token::Number(n)) => Ok(Node::Number(n)),
            Some(Token::JsonPath(path)) => Ok(Node::Variable(self.variable_index(path))),
            Some(Token::LParen) => {
                let node = self.expression()?;
                self.expect(&Token::RParen)?;
                Ok(node)
            }
            Some(Token::Ident(name)) => self.identifier(&name),
            Some(token) => Err(ExpressionError::Parse(format!(
                "unexpected {}",
                describe(&token)
            ))),
            None => Err(ExpressionError::Parse(
                "unexpected end of expression".to_string(),
            )),
        }
    }

    fn identifier(&mut self, name: &str) -> Result<Node, ExpressionError> {
        if self.peek() != Some(&Token::LParen) {
            return match name {
                "PI" => Ok(Node::Number(std::f64::consts::PI)),
                "E" => Ok(Node::Number(std::f64::consts::E)),
                _ => Err(ExpressionError::Parse(format!(
                    "unknown identifier '{name}' (JSONPath variables start with '$.')"
                ))),
            };
        }

        let function = Function::from_name(name)
            .ok_or_else(|| ExpressionError::Parse(format!("unknown function '{name}'")))?;
        self.pos += 1; // consume '('

        let mut args = vec![self.expression()?];
        while self.peek() == Some(&Token::Comma) {
            self.pos += 1;
            args.push(self.expression()?);
        }
        self.expect(&Token::RParen)?;

        let (min, max) = function.arity();
        if args.len() < min || max.is_some_and(|max| args.len() > max) {
            let expected = match max {
                Some(max) if max == min => format!("{min}"),
                Some(max) => format!("{min} to {max}"),
                None => format!("at least {min}"),
            };
            return Err(ExpressionError::Parse(format!(
                "function '{name}' expects {expected} argument(s), got {}",
                args.len()
            )));
        }

        Ok(Node::Call(function, args))
    }

    fn variable_index(&mut self, path: String) -> usize {
        if let Some(index) = self.variables.iter().position(|v| *v == path) {
            return index;
        }
        self.variables.push(path);
        self.variables.len() - 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn variables(text: &str) -> Vec<String> {
        match parse(text) {
            Ok(parsed) => parsed.variables,
            Err(e) => panic!("failed to parse '{text}': {e}"),
        }
    }

    #[test]
    fn test_tokenize_numbers() {
        let tokens = tokenize("1 2.5 .5 1e3 2.5E-2").expect("tokenize");
        assert_eq!(
            tokens,
            vec![
                Token::Number(1.0),
                Token::Number(2.5),
                Token::Number(0.5),
                Token::Number(1000.0),
                Token::Number(0.025),
            ]
        );
    }

    #[test]
    fn test_jsonpath_variables_extracted_in_order() {
        assert_eq!(
            variables("$.payload.b + $.payload.a * $.payload.b"),
            vec!["$.payload.b", "$.payload.a"]
        );
    }

    #[test]
    fn test_jsonpath_with_index_and_brackets() {
        assert_eq!(variables("$.topic[1] * 2"), vec!["$.topic[1]"]);
        assert_eq!(
            variables("$.payload['pm2.5'] + 1"),
            vec!["$.payload['pm2.5']"]
        );
        assert_eq!(
            variables("$.payload[\"a b\"] - 1"),
            vec!["$.payload[\"a b\"]"]
        );
    }

    #[test]
    fn test_jsonpath_followed_by_operator_without_spaces() {
        assert_eq!(
            variables("$.payload.a-$.payload.b"),
            vec!["$.payload.a", "$.payload.b"]
        );
    }

    #[test]
    fn test_unterminated_bracket_is_error() {
        assert!(parse("$.payload['x").is_err());
    }

    #[test]
    fn test_unknown_identifier_is_error() {
        assert!(parse("foo + 1").is_err());
        assert!(parse("bar(1)").is_err());
    }

    #[test]
    fn test_wrong_arity_is_error() {
        assert!(parse("sqrt(1, 2)").is_err());
        assert!(parse("pow(2)").is_err());
        assert!(parse("min()").is_err());
    }

    #[test]
    fn test_trailing_tokens_are_error() {
        assert!(parse("1 2").is_err());
        assert!(parse("(1 + 2))").is_err());
    }

    #[test]
    fn test_empty_is_error() {
        assert!(parse("").is_err());
        assert!(parse("   ").is_err());
    }

    #[test]
    fn test_excessive_nesting_is_error() {
        let deep = format!("{}1{}", "(".repeat(500), ")".repeat(500));
        assert!(parse(&deep).is_err());
        let unary = format!("{}1", "-".repeat(500));
        assert!(parse(&unary).is_err());
    }
}
