use super::{State, error};
use brush_parser::ast::{
    ArithmeticExpr as Expr, ArithmeticTarget, BinaryOperator as Binary, UnaryAssignmentOperator,
    UnaryOperator as Unary,
};
use std::io;

pub(super) fn parse(source: &str) -> io::Result<Expr> {
    brush_parser::arithmetic::parse(source).map_err(|e| error(format!("arithmetic: {e}")))
}

pub(super) fn evaluate(state: &mut State, expr: &Expr) -> io::Result<i64> {
    eval(state, expr, 0)
}

fn read_target(state: &mut State, target: &ArithmeticTarget, depth: usize) -> io::Result<i64> {
    let value = match target {
        ArithmeticTarget::Variable(name) => state.expand(name)?,
        ArithmeticTarget::ArrayElement(name, index) => {
            let index = eval(state, index, depth)?.to_string();
            state.array_element(name, &index).unwrap_or_default()
        }
    };
    if value.trim().is_empty() {
        Ok(0)
    } else {
        eval(state, &parse(&value)?, depth)
    }
}

fn write_target(
    state: &mut State,
    target: &ArithmeticTarget,
    value: i64,
    depth: usize,
) -> io::Result<()> {
    match target {
        ArithmeticTarget::Variable(name) => state.assign(name, value.to_string(), false),
        ArithmeticTarget::ArrayElement(name, index) => {
            let index = eval(state, index, depth)?;
            state.assign_array_element(name, index, value.to_string())
        }
    }
}

fn eval(state: &mut State, expr: &Expr, depth: usize) -> io::Result<i64> {
    if depth >= 80 {
        return Err(error("arithmetic recursion limit reached"));
    }
    let next = depth + 1;
    Ok(match expr {
        Expr::Literal(value) => *value,
        Expr::Reference(target) => read_target(state, target, next)?,
        Expr::UnaryOp(op, operand) => {
            let operand = eval(state, operand, next)?;
            match op {
                Unary::UnaryPlus => operand,
                Unary::UnaryMinus => operand.wrapping_neg(),
                Unary::BitwiseNot => !operand,
                Unary::LogicalNot => i64::from(operand == 0),
            }
        }
        Expr::BinaryOp(op, left, right) => {
            let left = eval(state, left, next)?;
            match op {
                Binary::LogicalAnd if left == 0 => 0,
                Binary::LogicalOr if left != 0 => 1,
                _ => binary(*op, left, eval(state, right, next)?)?,
            }
        }
        Expr::Conditional(condition, yes, no) => {
            let branch = if eval(state, condition, next)? != 0 {
                yes
            } else {
                no
            };
            eval(state, branch, next)?
        }
        Expr::Assignment(target, value) => {
            let value = eval(state, value, next)?;
            write_target(state, target, value, next)?;
            value
        }
        Expr::BinaryAssignment(op, target, right) => {
            let before = read_target(state, target, next)?;
            let right = eval(state, right, next)?;
            let value = binary(*op, before, right)?;
            write_target(state, target, value, next)?;
            value
        }
        Expr::UnaryAssignment(op, target) => {
            let before = read_target(state, target, next)?;
            let (delta, postfix) = match op {
                UnaryAssignmentOperator::PrefixIncrement => (1, false),
                UnaryAssignmentOperator::PrefixDecrement => (-1, false),
                UnaryAssignmentOperator::PostfixIncrement => (1, true),
                UnaryAssignmentOperator::PostfixDecrement => (-1, true),
            };
            let after = before.wrapping_add(delta);
            write_target(state, target, after, next)?;
            if postfix { before } else { after }
        }
    })
}

fn binary(op: Binary, l: i64, r: i64) -> io::Result<i64> {
    use Binary::*;
    Ok(match op {
        Power => {
            l.wrapping_pow(u32::try_from(r).map_err(|_| error("arithmetic exponent out of range"))?)
        }
        Multiply => l.wrapping_mul(r),
        Divide | Modulo if r == 0 => return Err(error("arithmetic division by zero")),
        Divide => l.wrapping_div(r),
        Modulo => l.wrapping_rem(r),
        Comma => r,
        Add => l.wrapping_add(r),
        Subtract => l.wrapping_sub(r),
        ShiftLeft => l.wrapping_shl(r as u32),
        ShiftRight => l.wrapping_shr(r as u32),
        LessThan => i64::from(l < r),
        LessThanOrEqualTo => i64::from(l <= r),
        GreaterThan => i64::from(l > r),
        GreaterThanOrEqualTo => i64::from(l >= r),
        Equals => i64::from(l == r),
        NotEquals => i64::from(l != r),
        BitwiseAnd => l & r,
        BitwiseXor => l ^ r,
        BitwiseOr => l | r,
        LogicalAnd => i64::from(l != 0 && r != 0),
        LogicalOr => i64::from(l != 0 || r != 0),
    })
}
