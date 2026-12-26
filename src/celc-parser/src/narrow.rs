use crate::Expr;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NarrowInt {
    I8,
    U8,
    I16,
    U16,
    I32,
    U32,
}

impl NarrowInt {
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "i8" => Self::I8,
            "u8" => Self::U8,
            "i16" => Self::I16,
            "u16" => Self::U16,
            "i32" => Self::I32,
            "u32" => Self::U32,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::I8 => "i8",
            Self::U8 => "u8",
            Self::I16 => "i16",
            Self::U16 => "u16",
            Self::I32 => "i32",
            Self::U32 => "u32",
        }
    }

    pub fn bits(self) -> u32 {
        match self {
            Self::I8 | Self::U8 => 8,
            Self::I16 | Self::U16 => 16,
            Self::I32 | Self::U32 => 32,
        }
    }

    pub fn signed(self) -> bool {
        matches!(self, Self::I8 | Self::I16 | Self::I32)
    }

    pub fn contains(self, value: i128) -> bool {
        if self.signed() {
            let limit = 1i128 << (self.bits() - 1);
            (-limit..limit).contains(&value)
        } else {
            (0..(1i128 << self.bits())).contains(&value)
        }
    }
}

pub fn integer_literal(expr: &Expr) -> Option<i128> {
    match expr {
        Expr::Integer(value) => Some(i128::from(*value)),
        Expr::UnsignedInteger(value) => Some(i128::from(*value)),
        Expr::Unary { operator, operand } if operator == "-" => integer_literal(operand)?.checked_neg(),
        Expr::Group(inner) => integer_literal(inner),
        _ => None,
    }
}

/// Extract the target integer type name from an internal `as?<target>` unary operator (`P1-11`).
pub fn checked_cast_target(operator: &str) -> Option<&str> {
    operator.strip_prefix("as?").filter(|t| {
        matches!(*t, "u8" | "u16" | "u32" | "u64" | "u128" | "i8" | "i16" | "i32" | "i64" | "i128")
    })
}

/// Extract the explicit integer type name from a suffixed integer literal (`0u64`, `42i32`, etc.).
pub fn typed_int_literal_target(operator: &str) -> Option<&'static str> {
    Some(match operator {
        "lit:i8" => "i8",
        "lit:u8" => "u8",
        "lit:i16" => "i16",
        "lit:u16" => "u16",
        "lit:i32" => "i32",
        "lit:u32" => "u32",
        "lit:i64" => "i64",
        "lit:u64" => "u64",
        "lit:i128" => "i128",
        "lit:u128" => "u128",
        _ => return None,
    })
}
