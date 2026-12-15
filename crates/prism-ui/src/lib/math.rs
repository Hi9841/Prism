//! Safe math evaluation: a small recursive-descent parser for arithmetic,
//! powers, parentheses, and standard math functions/constants.

pub struct EvalResult {
    pub value: f64,
    pub expr: String,
}

type MathFn = fn(f64) -> f64;

const KNOWN_FUNCS: &[(&str, MathFn)] = &[
    ("sqrt", f64::sqrt),
    ("abs", f64::abs),
    ("floor", f64::floor),
    ("ceil", f64::ceil),
    ("round", f64::round),
    ("ln", f64::ln),
    ("log", f64::log10),
    ("sin", f64::sin),
    ("cos", f64::cos),
    ("tan", f64::tan),
    ("asin", f64::asin),
    ("acos", f64::acos),
    ("atan", f64::atan),
    ("exp", f64::exp),
];

const KNOWN_CONSTS: &[(&str, f64)] = &[
    ("pi", std::f64::consts::PI),
    ("e", std::f64::consts::E),
    ("tau", std::f64::consts::TAU),
];

fn func(name: &str) -> Option<fn(f64) -> f64> {
    KNOWN_FUNCS.iter().find(|(k, _)| *k == name).map(|(_, f)| *f)
}

fn constant(name: &str) -> Option<f64> {
    KNOWN_CONSTS.iter().find(|(k, _)| *k == name).map(|(_, v)| *v)
}

fn only_math_chars(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_digit() || c.is_ascii_lowercase() || c.is_whitespace() || ".+-*/^%()".contains(c))
}

fn rewrite_symbols(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '×' => out.push('*'),
            '÷' => out.push('/'),
            'π' => out.push_str("pi"),
            '√' => {
                out.push_str("sqrt(");
                let mut num = String::new();
                while let Some(&next) = chars.peek() {
                    if next.is_ascii_digit() || next == '.' {
                        num.push(next);
                        chars.next();
                    } else {
                        break;
                    }
                }
                if !num.is_empty() {
                    out.push_str(&num);
                    out.push(')');
                }
            }
            _ => out.push(c),
        }
    }
    out
}

fn has_ident(s: &str, check: impl Fn(&str) -> bool) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_lowercase() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_lowercase() {
                i += 1;
            }
            let word = &s[start..i];
            let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
            let right_ok = i == bytes.len() || !bytes[i].is_ascii_alphanumeric();
            if left_ok && right_ok && check(word) {
                return true;
            }
        } else {
            i += 1;
        }
    }
    false
}

fn is_plain_literal(s: &str) -> bool {
    let mut dots = 0usize;
    let mut saw_digit = false;
    for byte in s.bytes() {
        if byte.is_ascii_digit() {
            saw_digit = true;
        } else if byte == b'.' && saw_digit && dots == 0 {
            dots += 1;
            saw_digit = false;
        } else {
            return false;
        }
    }
    saw_digit
}

fn normalize(input: &str) -> Option<String> {
    let s = input.trim().to_lowercase();
    let length = s.chars().count();
    if length == 0 || length > 120 {
        return None;
    }
    let s = rewrite_symbols(&s);
    if !only_math_chars(&s) {
        return None;
    }
    if !s.bytes().any(|b| b.is_ascii_digit()) && !has_ident(&s, |w| constant(w).is_some()) {
        return None;
    }
    Some(s)
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Num(f64),
    Op(char),
    LParen,
    RParen,
    Ident(String),
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

type Parsed = Result<f64, ()>;

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.pos).cloned();
        self.pos += 1;
        token
    }

    fn parse(&mut self) -> Parsed {
        let v = self.expr()?;
        if self.pos != self.tokens.len() {
            return Err(());
        }
        Ok(v)
    }

    fn expr(&mut self) -> Parsed {
        let mut v = self.term()?;
        loop {
            match self.peek() {
                Some(Token::Op(op @ ('+' | '-'))) => {
                    let op = *op;
                    self.next();
                    let rhs = self.term()?;
                    v = if op == '+' { v + rhs } else { v - rhs };
                }
                _ => return Ok(v),
            }
        }
    }

    fn term(&mut self) -> Parsed {
        let mut v = self.factor()?;
        loop {
            match self.peek() {
                Some(Token::Op(op @ ('*' | '/' | '%'))) => {
                    let op = *op;
                    self.next();
                    let rhs = self.factor()?;
                    v = match op {
                        '*' => v * rhs,
                        '/' => v / rhs,
                        _ => v % rhs,
                    };
                }
                _ => return Ok(v),
            }
        }
    }

    fn factor(&mut self) -> Parsed {
        if let Some(Token::Op(op @ ('-' | '+'))) = self.peek() {
            let op = *op;
            self.next();
            let v = self.factor()?;
            return Ok(if op == '-' { -v } else { v });
        }
        let v = self.primary()?;
        if let Some(Token::Op('^')) = self.peek() {
            self.next();
            let exponent = self.factor()?;
            return Ok(v.powf(exponent));
        }
        Ok(v)
    }

    fn primary(&mut self) -> Parsed {
        match self.next().ok_or(())? {
            Token::Num(v) => Ok(v),
            Token::LParen => {
                let v = self.expr()?;
                match self.next() {
                    Some(Token::RParen) => Ok(v),
                    _ => Err(()),
                }
            }
            Token::Ident(name) => {
                if let Some(value) = constant(&name) {
                    return Ok(value);
                }
                let f = func(&name).ok_or(())?;
                if self.next() != Some(Token::LParen) {
                    return Err(());
                }
                let arg = self.expr()?;
                if self.next() != Some(Token::RParen) {
                    return Err(());
                }
                Ok(f(arg))
            }
            _ => Err(()),
        }
    }
}

fn tokenize(s: &str) -> Result<Vec<Token>, ()> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c.is_ascii_digit() || c == '.' {
            let mut j = i;
            while j < chars.len() && (chars[j].is_ascii_digit() || chars[j] == '.') {
                j += 1;
            }
            let text: String = chars[i..j].iter().collect();
            let num: f64 = text.parse().map_err(|_| ())?;
            if !num.is_finite() {
                return Err(());
            }
            out.push(Token::Num(num));
            i = j;
            continue;
        }
        if c.is_ascii_lowercase() {
            let mut j = i;
            while j < chars.len() && chars[j].is_ascii_lowercase() {
                j += 1;
            }
            out.push(Token::Ident(chars[i..j].iter().collect()));
            i = j;
            continue;
        }
        if "+-*/^%".contains(c) {
            out.push(Token::Op(c));
            i += 1;
            continue;
        }
        match c {
            '(' => out.push(Token::LParen),
            ')' => out.push(Token::RParen),
            _ => return Err(()),
        }
        i += 1;
    }
    Ok(out)
}

/// Formats a calculator result: up to 6 significant digits, no trailing zeros.
pub fn format_number(n: f64) -> String {
    if !n.is_finite() {
        return "Undefined".into();
    }
    let n = if n == 0.0 { 0.0 } else { n };
    if n.fract() == 0.0 && n.abs() < 1e15 {
        return format!("{:.0}", n);
    }
    let abs = n.abs();
    if !(1e-5..1e12).contains(&abs) {
        let sci = format!("{:.5e}", n);
        if let Some((mantissa, exp)) = sci.split_once('e') {
            let trimmed = mantissa.trim_end_matches('0').trim_end_matches('.');
            return format!("{trimmed}e{exp}");
        }
        return sci;
    }
    let mag = abs.log10().floor() as i32;
    let decimals = (5 - mag).max(0) as usize;
    let factor = 10f64.powi(decimals as i32);
    let rounded = (n * factor).round() / factor;
    let rounded = if rounded == 0.0 { 0.0 } else { rounded };
    let text = format!("{:.*}", decimals, rounded);
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        text
    }
}

/// Evaluates `input` as a math expression if valid.
pub fn try_evaluate(input: &str) -> Option<EvalResult> {
    let s = normalize(input)?;
    let tokens = tokenize(&s).ok()?;
    let value = Parser { tokens, pos: 0 }.parse().ok()?;
    Some(EvalResult { value, expr: s.chars().filter(|c| !c.is_whitespace()).collect() })
}

/// True when a query is math-like enough to surface the calculator.
pub fn is_math_like(input: &str) -> bool {
    let s = input.trim().to_lowercase();
    let length = s.chars().count();
    if length == 0 || length > 120 {
        return false;
    }
    let s = rewrite_symbols(&s);
    if !only_math_chars(&s) {
        return false;
    }

    let known_math_token = has_ident(&s, |w| func(w).is_some() || constant(w).is_some());
    let has_operator = s.chars().any(|c| "+-*/^%()".contains(c));
    let is_literal = is_plain_literal(&s);
    let has_digit = s.bytes().any(|b| b.is_ascii_digit());
    if !has_digit && !known_math_token {
        return false;
    }
    if !has_operator && !is_literal && !known_math_token {
        return false;
    }
    if s.bytes().any(|b| b.is_ascii_lowercase()) && !known_math_token {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_arithmetic_and_functions() {
        assert_eq!(format_number(try_evaluate("12*8").unwrap().value), "96");
        assert_eq!(format_number(try_evaluate("2 + 2").unwrap().value), "4");
        assert_eq!(format_number(try_evaluate("√16 + 1").unwrap().value), "5");
        assert_eq!(format_number(try_evaluate("10 / 3").unwrap().value), "3.33333");
        assert_eq!(format_number(try_evaluate("pi").unwrap().value), "3.14159");
        assert_eq!(format_number(try_evaluate("-2^2").unwrap().value), "-4");
    }

    #[test]
    fn rejects_non_math_app_names() {
        assert!(!is_math_like("vlc3"));
        assert!(!is_math_like("7zip"));
        assert!(!is_math_like("notepad"));
        assert!(is_math_like("12*8"));
        assert!(is_math_like("sqrt(9)"));
        assert!(is_math_like("pi"));
    }
}
