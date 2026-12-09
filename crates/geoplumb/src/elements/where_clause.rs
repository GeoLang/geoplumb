use std::cmp::Ordering;
use std::collections::HashMap;

use serde_json::Value;
use sqlparser::ast::{BinaryOperator, Expr, InTarget, UnaryOperator, Value as SqlValue};
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::Parser;

use crate::error::{Error, Result};

#[derive(Debug)]
pub struct WhereClause(Condition);

#[derive(Debug)]
enum Condition {
    And(Box<Condition>, Box<Condition>),
    Or(Box<Condition>, Box<Condition>),
    Not(Box<Condition>),
    Compare {
        left: Operand,
        accepted: &'static [Ordering],
        right: Operand,
    },
    In {
        operand: Operand,
        list: Vec<Operand>,
    },
    Between {
        operand: Operand,
        low: Operand,
        high: Operand,
    },
    Like {
        operand: Operand,
        pattern: Vec<LikeToken>,
        case_insensitive: bool,
    },
    IsNull(Operand),
}

#[derive(Debug)]
enum Operand {
    Field(String),
    Number(f64),
    Text(String),
    Null,
}

#[derive(Debug)]
enum LikeToken {
    AnySequence,
    AnyCharacter,
    Character(char),
}

enum Datum<'a> {
    Null,
    Number(f64),
    Text(&'a str),
}

fn unsupported(expression: &Expr) -> Error {
    Error::Expression(format!(
        "{expression} is not in the where clause subset: comparisons, AND, OR, NOT, IN, \
         BETWEEN, LIKE, ILIKE and IS NULL over fields and string or number literals"
    ))
}

fn operand(expression: &Expr) -> Result<Operand> {
    match expression {
        Expr::Nested(inner) => operand(inner),
        Expr::Identifier(identifier) => Ok(Operand::Field(identifier.value.clone())),
        Expr::Value(value) => match &value.value {
            SqlValue::SingleQuotedString(text) => Ok(Operand::Text(text.clone())),
            SqlValue::Null => Ok(Operand::Null),
            SqlValue::Number(..) => value
                .value
                .to_string()
                .parse()
                .map(Operand::Number)
                .map_err(|_| unsupported(expression)),
            _ => Err(unsupported(expression)),
        },
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match operand(expr)? {
            Operand::Number(number) => Ok(Operand::Number(-number)),
            _ => Err(unsupported(expression)),
        },
        _ => Err(unsupported(expression)),
    }
}

fn like_pattern(
    pattern: &Expr,
    escape: Option<&Expr>,
    case_insensitive: bool,
    whole: &Expr,
) -> Result<Vec<LikeToken>> {
    let Operand::Text(pattern) = operand(pattern)? else {
        return Err(unsupported(whole));
    };
    let literal = |character: char| match case_insensitive {
        true => LikeToken::Character(character.to_ascii_lowercase()),
        false => LikeToken::Character(character),
    };
    let escape = match escape.map(operand).transpose()? {
        None => None,
        Some(Operand::Text(escape)) if escape.chars().count() == 1 => escape.chars().next(),
        Some(_) => return Err(unsupported(whole)),
    };
    let mut tokens = Vec::new();
    let mut characters = pattern.chars();
    while let Some(character) = characters.next() {
        tokens.push(match character {
            _ if Some(character) == escape => match characters.next() {
                Some(escaped) => literal(escaped),
                None => return Err(unsupported(whole)),
            },
            '%' => LikeToken::AnySequence,
            '_' => LikeToken::AnyCharacter,
            _ => literal(character),
        });
    }
    Ok(tokens)
}

fn negate(negated: bool, condition: Condition) -> Condition {
    match negated {
        true => Condition::Not(Box::new(condition)),
        false => condition,
    }
}

fn condition(expression: &Expr) -> Result<Condition> {
    let boxed = |expression: &Expr| condition(expression).map(Box::new);
    Ok(match expression {
        Expr::Nested(inner) => condition(inner)?,
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => Condition::Not(boxed(expr)?),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => Condition::And(boxed(left)?, boxed(right)?),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Or,
            right,
        } => Condition::Or(boxed(left)?, boxed(right)?),
        Expr::BinaryOp { left, op, right } => {
            let accepted: &[Ordering] = match op {
                BinaryOperator::Eq => &[Ordering::Equal],
                BinaryOperator::NotEq => &[Ordering::Less, Ordering::Greater],
                BinaryOperator::Lt => &[Ordering::Less],
                BinaryOperator::LtEq => &[Ordering::Less, Ordering::Equal],
                BinaryOperator::Gt => &[Ordering::Greater],
                BinaryOperator::GtEq => &[Ordering::Greater, Ordering::Equal],
                _ => return Err(unsupported(expression)),
            };
            Condition::Compare {
                left: operand(left)?,
                accepted,
                right: operand(right)?,
            }
        }
        Expr::In {
            expr,
            target: InTarget::List(list),
            negated,
            global: false,
        } => negate(
            *negated,
            Condition::In {
                operand: operand(expr)?,
                list: list.iter().map(operand).collect::<Result<_>>()?,
            },
        ),
        Expr::Between {
            expr,
            negated,
            low,
            high,
        } => negate(
            *negated,
            Condition::Between {
                operand: operand(expr)?,
                low: operand(low)?,
                high: operand(high)?,
            },
        ),
        Expr::Like {
            negated,
            any: false,
            expr,
            pattern,
            escape_char,
        } => negate(
            *negated,
            Condition::Like {
                operand: operand(expr)?,
                pattern: like_pattern(pattern, escape_char.as_deref(), false, expression)?,
                case_insensitive: false,
            },
        ),
        Expr::ILike {
            negated,
            any: false,
            expr,
            pattern,
            escape_char,
        } => negate(
            *negated,
            Condition::Like {
                operand: operand(expr)?,
                pattern: like_pattern(pattern, escape_char.as_deref(), true, expression)?,
                case_insensitive: true,
            },
        ),
        Expr::IsNull(expr) => Condition::IsNull(operand(expr)?),
        Expr::IsNotNull(expr) => Condition::Not(Box::new(Condition::IsNull(operand(expr)?))),
        _ => return Err(unsupported(expression)),
    })
}

fn datum<'a>(operand: &'a Operand, properties: &'a HashMap<String, Value>) -> Result<Datum<'a>> {
    Ok(match operand {
        Operand::Number(number) => Datum::Number(*number),
        Operand::Text(text) => Datum::Text(text),
        Operand::Null => Datum::Null,
        Operand::Field(name) => {
            // ogr sql matches field names ignoring case
            let property = properties.get(name).or_else(|| {
                properties
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))
                    .map(|(_, value)| value)
            });
            match property {
                None | Some(Value::Null) => Datum::Null,
                // ogr reads a json boolean as an integer field
                Some(Value::Bool(flag)) => Datum::Number(f64::from(u8::from(*flag))),
                Some(Value::Number(number)) => {
                    Datum::Number(number.as_f64().expect("serde_json numbers are finite"))
                }
                Some(Value::String(text)) => Datum::Text(text),
                Some(other) => {
                    return Err(Error::Expression(format!(
                        "field {name} holds {other}, and a where clause compares numbers and strings"
                    )));
                }
            }
        }
    })
}

fn compare(left: &Datum, right: &Datum) -> Result<Option<Ordering>> {
    match (left, right) {
        (Datum::Null, _) | (_, Datum::Null) => Ok(None),
        (Datum::Number(left), Datum::Number(right)) => Ok(left.partial_cmp(right)),
        // ogr sql compares strings ignoring case, LIKE excepted
        (Datum::Text(left), Datum::Text(right)) => Ok(Some(
            left.to_ascii_lowercase().cmp(&right.to_ascii_lowercase()),
        )),
        (Datum::Number(number), Datum::Text(text)) | (Datum::Text(text), Datum::Number(number)) => {
            Err(Error::Expression(format!(
                "{number} is a number and {text:?} a string, and a where clause compares like with like"
            )))
        }
    }
}

fn like_matches(text: &[char], pattern: &[LikeToken]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some((LikeToken::AnySequence, rest)) => {
            (0..=text.len()).any(|skipped| like_matches(&text[skipped..], rest))
        }
        Some((LikeToken::AnyCharacter, rest)) => !text.is_empty() && like_matches(&text[1..], rest),
        Some((LikeToken::Character(character), rest)) => {
            text.first() == Some(character) && like_matches(&text[1..], rest)
        }
    }
}

fn and(left: Option<bool>, right: Option<bool>) -> Option<bool> {
    // sql's three-valued logic: None is unknown, which a comparison with null gives
    match (left, right) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

fn or(left: Option<bool>, right: Option<bool>) -> Option<bool> {
    match (left, right) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

impl Condition {
    fn evaluate(&self, properties: &HashMap<String, Value>) -> Result<Option<bool>> {
        let value = |operand| datum(operand, properties);
        Ok(match self {
            Condition::And(left, right) => {
                and(left.evaluate(properties)?, right.evaluate(properties)?)
            }
            Condition::Or(left, right) => {
                or(left.evaluate(properties)?, right.evaluate(properties)?)
            }
            Condition::Not(inner) => inner.evaluate(properties)?.map(|truth| !truth),
            Condition::Compare {
                left,
                accepted,
                right,
            } => {
                compare(&value(left)?, &value(right)?)?.map(|ordering| accepted.contains(&ordering))
            }
            Condition::In { operand, list } => {
                let operand = value(operand)?;
                let mut truth = Some(false);
                for member in list {
                    let equal = compare(&operand, &value(member)?)?.map(Ordering::is_eq);
                    truth = or(truth, equal);
                }
                truth
            }
            Condition::Between { operand, low, high } => {
                let operand = value(operand)?;
                let above_low = compare(&operand, &value(low)?)?.map(Ordering::is_ge);
                let below_high = compare(&operand, &value(high)?)?.map(Ordering::is_le);
                and(above_low, below_high)
            }
            Condition::Like {
                operand,
                pattern,
                case_insensitive,
            } => match value(operand)? {
                Datum::Null => None,
                Datum::Text(text) => {
                    let text = match case_insensitive {
                        true => text.to_ascii_lowercase(),
                        false => text.to_string(),
                    };
                    Some(like_matches(&text.chars().collect::<Vec<_>>(), pattern))
                }
                Datum::Number(number) => {
                    return Err(Error::Expression(format!(
                        "LIKE matches strings, and {number} is a number"
                    )));
                }
            },
            Condition::IsNull(operand) => Some(matches!(value(operand)?, Datum::Null)),
        })
    }
}

impl WhereClause {
    pub fn parse(text: &str) -> Result<WhereClause> {
        let parse_error = |e: sqlparser::parser::ParserError| {
            Error::Expression(format!("where clause {text:?}: {e}"))
        };
        let mut parser = Parser::new(&GenericDialect {})
            .try_with_sql(text)
            .map_err(parse_error)?;
        let expression = parser.parse_expr().map_err(parse_error)?;
        let rest = parser.peek_token();
        if rest.token != sqlparser::tokenizer::Token::EOF {
            return Err(Error::Expression(format!(
                "where clause {text:?} goes on past its condition at {rest}"
            )));
        }
        condition(&expression).map(WhereClause)
    }

    pub fn matches(&self, properties: &HashMap<String, Value>) -> Result<bool> {
        Ok(self.0.evaluate(properties)? == Some(true))
    }
}
