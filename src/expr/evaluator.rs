//! Evaluation of parsed expressions.

use super::parser::{self, BinaryOp, Function, Node};
use crate::error::ExpressionError;
use std::collections::HashMap;

/// A parsed arithmetic expression.
///
/// All arithmetic uses 64-bit floats, so `7 / 2` is `3.5`. JSONPath references
/// (`$.payload.temp`, `$.topic[1]`, ...) are variables that are resolved when
/// the expression is evaluated.
#[derive(Debug, Clone, PartialEq)]
pub struct Expression {
    source: String,
    root: Node,
    variables: Vec<String>,
}

impl Expression {
    /// Parse an expression. A leading `=` (as used in field specs) is ignored.
    ///
    /// # Errors
    ///
    /// Returns [`ExpressionError::Parse`] if the text is not a valid expression.
    pub fn parse(text: &str) -> Result<Self, ExpressionError> {
        let source = strip_prefix(text);
        let parsed = parser::parse(source)?;
        Ok(Self {
            source: source.to_string(),
            root: parsed.root,
            variables: parsed.variables,
        })
    }

    /// The expression text, without the leading `=`.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// JSONPath expressions referenced by this expression, in order of first use.
    #[must_use]
    pub fn variables(&self) -> &[String] {
        &self.variables
    }

    /// Evaluate the expression, resolving each JSONPath variable with `resolve`.
    ///
    /// # Errors
    ///
    /// Returns [`ExpressionError::MissingVariable`] if `resolve` returns `None`
    /// for a referenced variable, and [`ExpressionError::Evaluation`] if the
    /// result is not a finite number (for example after a division by zero).
    pub fn evaluate<F>(&self, mut resolve: F) -> Result<f64, ExpressionError>
    where
        F: FnMut(&str) -> Option<f64>,
    {
        let values = self
            .variables
            .iter()
            .map(|path| resolve(path).ok_or_else(|| ExpressionError::MissingVariable(path.clone())))
            .collect::<Result<Vec<f64>, _>>()?;

        let result = eval(&self.root, &values);
        if result.is_finite() {
            Ok(result)
        } else {
            Err(ExpressionError::Evaluation(format!(
                "'{}' did not produce a finite number ({result})",
                self.source
            )))
        }
    }
}

/// Evaluate an expression with variables given as a map keyed by JSONPath
/// (for example `"$.payload"`).
///
/// # Errors
///
/// Returns an error if the expression cannot be parsed, a variable is missing,
/// or the result is not a finite number.
pub fn evaluate_expression<S: std::hash::BuildHasher>(
    expression: &str,
    variables: &HashMap<String, f64, S>,
) -> Result<f64, ExpressionError> {
    Expression::parse(expression)?.evaluate(|path| variables.get(path).copied())
}

fn strip_prefix(text: &str) -> &str {
    let trimmed = text.trim_start();
    trimmed.strip_prefix('=').unwrap_or(trimmed).trim()
}

fn eval(node: &Node, values: &[f64]) -> f64 {
    match node {
        Node::Number(n) => *n,
        // Indices are assigned by the parser and always within bounds.
        Node::Variable(index) => values.get(*index).copied().unwrap_or(f64::NAN),
        Node::Neg(inner) => -eval(inner, values),
        Node::Binary(op, lhs, rhs) => {
            let a = eval(lhs, values);
            let b = eval(rhs, values);
            match op {
                BinaryOp::Add => a + b,
                BinaryOp::Sub => a - b,
                BinaryOp::Mul => a * b,
                BinaryOp::Div => a / b,
                BinaryOp::Rem => a % b,
                BinaryOp::Pow => a.powf(b),
            }
        }
        Node::Call(function, args) => {
            let args: Vec<f64> = args.iter().map(|arg| eval(arg, values)).collect();
            call(*function, &args)
        }
    }
}

fn call(function: Function, args: &[f64]) -> f64 {
    let x = args.first().copied().unwrap_or(f64::NAN);
    let y = args.get(1).copied();
    match function {
        Function::Abs => x.abs(),
        Function::Ceil => x.ceil(),
        Function::Floor => x.floor(),
        Function::Trunc => x.trunc(),
        Function::Round => match y {
            None => x.round(),
            Some(digits) => {
                let factor = 10f64.powf(digits.trunc());
                (x * factor).round() / factor
            }
        },
        Function::Sqrt => x.sqrt(),
        Function::Exp => x.exp(),
        Function::Ln => x.ln(),
        Function::Log => match y {
            None => x.ln(),
            Some(base) => x.log(base),
        },
        Function::Log10 => x.log10(),
        Function::Log2 => x.log2(),
        Function::Sin => x.sin(),
        Function::Cos => x.cos(),
        Function::Tan => x.tan(),
        Function::Asin => x.asin(),
        Function::Acos => x.acos(),
        Function::Atan => x.atan(),
        Function::Atan2 => x.atan2(y.unwrap_or(f64::NAN)),
        Function::Pow => x.powf(y.unwrap_or(f64::NAN)),
        Function::Min => args.iter().copied().fold(f64::INFINITY, f64::min),
        Function::Max => args.iter().copied().fold(f64::NEG_INFINITY, f64::max),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval_str(text: &str) -> f64 {
        match evaluate_expression(text, &HashMap::new()) {
            Ok(v) => v,
            Err(e) => panic!("'{text}' failed: {e}"),
        }
    }

    fn eval_with(text: &str, vars: &[(&str, f64)]) -> Result<f64, ExpressionError> {
        let map: HashMap<String, f64> = vars.iter().map(|(k, v)| ((*k).to_string(), *v)).collect();
        evaluate_expression(text, &map)
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn test_simple_addition() {
        assert_close(eval_str("= 1 + 2"), 3.0);
    }

    #[test]
    fn test_expression_without_equals() {
        assert_close(eval_str("1 + 2"), 3.0);
    }

    #[test]
    fn test_multiplication() {
        assert_close(eval_str("= 5 * 3"), 15.0);
    }

    #[test]
    fn test_division() {
        assert_close(eval_str("= 10 / 2"), 5.0);
    }

    #[test]
    fn test_division_is_floating_point() {
        assert_close(eval_str("= 7 / 2"), 3.5);
        assert_close(eval_str("= 9 / 5"), 1.8);
    }

    #[test]
    fn test_operator_precedence() {
        assert_close(eval_str("= 2 + 3 * 4"), 14.0);
        assert_close(eval_str("= (2 + 3) * 4"), 20.0);
        assert_close(eval_str("= 10 - 4 - 3"), 3.0);
        assert_close(eval_str("= 64 / 4 / 2"), 8.0);
    }

    #[test]
    fn test_power_operation() {
        assert_close(eval_str("= 2 ^ 3"), 8.0);
    }

    #[test]
    fn test_power_is_right_associative() {
        assert_close(eval_str("= 2 ^ 3 ^ 2"), 512.0);
    }

    #[test]
    fn test_power_binds_tighter_than_unary_minus() {
        assert_close(eval_str("= -2 ^ 2"), -4.0);
        assert_close(eval_str("= (-2) ^ 2"), 4.0);
        assert_close(eval_str("= 2 ^ -1"), 0.5);
    }

    #[test]
    fn test_power_with_nested_parentheses() {
        assert_close(
            eval_with("= (($.payload + 1)) ^ 2", &[("$.payload", 2.0)]).expect("evaluation failed"),
            9.0,
        );
    }

    #[test]
    fn test_modulo_operation() {
        assert_close(eval_str("= 10 % 3"), 1.0);
        assert_close(eval_str("= 7.5 % 2"), 1.5);
    }

    #[test]
    fn test_negative_numbers() {
        assert_close(eval_str("= -5 + 10"), 5.0);
        assert_close(eval_str("= --5"), 5.0);
        assert_close(eval_str("= +5"), 5.0);
    }

    #[test]
    fn test_scientific_notation() {
        assert_close(eval_str("= 1e3 + 2.5E-1"), 1000.25);
    }

    #[test]
    fn test_whitespace_handling() {
        assert_close(eval_str("=   1   +   2   "), 3.0);
        assert_close(eval_str("=1+2"), 3.0);
    }

    #[test]
    fn test_expression_with_variable() {
        assert_close(
            eval_with("= $.payload * 2", &[("$.payload", 100.0)]).expect("evaluation failed"),
            200.0,
        );
    }

    #[test]
    fn test_expression_with_nested_variable() {
        assert_close(
            eval_with("= $.payload.value + 100", &[("$.payload.value", 50.0)])
                .expect("evaluation failed"),
            150.0,
        );
    }

    #[test]
    fn test_prefix_variable_does_not_shadow_longer_path() {
        let result = eval_with(
            "= $.payload + $.payload.offset",
            &[("$.payload", 1.0), ("$.payload.offset", 10.0)],
        );
        assert_close(result.expect("evaluation failed"), 11.0);
    }

    #[test]
    fn test_celsius_to_fahrenheit() {
        for (c, f) in [(0.0, 32.0), (100.0, 212.0), (37.0, 98.6), (-40.0, -40.0)] {
            assert_close(
                eval_with("= 32 + ($.payload * 9 / 5)", &[("$.payload", c)])
                    .expect("evaluation failed"),
                f,
            );
            // Same formula with the constant factor first must not use integer division.
            assert_close(
                eval_with("= 32 + 9 / 5 * $.payload", &[("$.payload", c)])
                    .expect("evaluation failed"),
                f,
            );
        }
    }

    #[test]
    fn test_functions() {
        assert_close(eval_str("= abs(-3)"), 3.0);
        assert_close(eval_str("= sqrt(16)"), 4.0);
        assert_close(eval_str("= floor(2.7) + ceil(2.1)"), 5.0);
        assert_close(eval_str("= round(2.5)"), 3.0);
        assert_close(eval_str("= round(2.71828, 2)"), 2.72);
        assert_close(eval_str("= trunc(-2.7)"), -2.0);
        assert_close(eval_str("= min(3, 1, 2) + max(3, 1, 2)"), 4.0);
        assert_close(eval_str("= pow(2, 10)"), 1024.0);
        assert_close(eval_str("= log10(1000)"), 3.0);
        assert_close(eval_str("= log2(8)"), 3.0);
        assert_close(eval_str("= log(8, 2)"), 3.0);
        assert_close(eval_str("= ln(E)"), 1.0);
        // The natural logarithm, as in mqtt2influxdb.
        assert_close(eval_str("= log(E)"), 1.0);
        assert_close(eval_str("= exp(0)"), 1.0);
        assert_close(eval_str("= sin(PI / 2)"), 1.0);
        assert_close(eval_str("= cos(0) + tan(0)"), 1.0);
        assert_close(eval_str("= atan2(1, 1) * 4"), std::f64::consts::PI);
    }

    #[test]
    fn test_missing_variable_is_error() {
        let result = eval_with("= $.payload.missing * 2", &[]);
        assert!(
            matches!(result, Err(ExpressionError::MissingVariable(p)) if p == "$.payload.missing")
        );
    }

    #[test]
    fn test_division_by_zero_is_error() {
        assert!(eval_with("= 1 / 0", &[]).is_err());
        assert!(eval_with("= 1 % 0", &[]).is_err());
        assert!(eval_with("= sqrt(-1)", &[]).is_err());
    }

    #[test]
    fn test_invalid_expression() {
        assert!(eval_with("= invalid (( syntax", &[]).is_err());
        assert!(eval_with("= (1 + 2", &[]).is_err());
        assert!(eval_with("= 1 +", &[]).is_err());
        assert!(eval_with("=", &[]).is_err());
    }

    #[test]
    fn test_parse_exposes_source_and_variables() {
        let expr = Expression::parse("= $.payload.a * $.topic[1]").expect("parse");
        assert_eq!(expr.source(), "$.payload.a * $.topic[1]");
        assert_eq!(expr.variables(), ["$.payload.a", "$.topic[1]"]);
    }
}
