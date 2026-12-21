//! Finite decimal values and bounded exact integer arithmetic.

use std::cmp::Ordering;
use std::convert::Infallible;
use std::error::Error;
use std::fmt;
use std::str::FromStr;

use crate::FiniteFloat;

const PRECISION: usize = 34;
const COEFFICIENT_LIMIT: u128 = 10_u128.pow(PRECISION as u32);
const MIN_ADJUSTED: i32 = -6143;
const MAX_ADJUSTED: i32 = 6144;
pub(crate) const TOKEN_LIMIT: usize = 4096;
const MAGNITUDE_DIGITS: usize = 12_400;
const WORK_CHUNK: usize = 256;
const LIMB_BASE: u64 = 1_000_000_000;

/// A canonical finite decimal, with at most 34 significant digits.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct DecimalNumber {
    coefficient: u128,
    exponent: i16,
    negative: bool,
}

/// Failure to construct an exact decimal value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum DecimalNumberError {
    InvalidSyntax,
    TokenTooLong,
    PrecisionExceeded,
    ExponentOutOfRange,
    NonCanonicalParts,
}

impl DecimalNumberError {
    pub(crate) const fn message(self) -> &'static str {
        match self {
            Self::InvalidSyntax => "invalid decimal syntax",
            Self::TokenTooLong => "decimal token exceeds 4096 bytes",
            Self::PrecisionExceeded => "decimal exceeds 34 significant digits",
            Self::ExponentOutOfRange => "decimal adjusted exponent is outside -6143..6144",
            Self::NonCanonicalParts => "noncanonical decimal parts",
        }
    }
}

impl fmt::Display for DecimalNumberError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl Error for DecimalNumberError {}

/// Failure to produce or project a decimal arithmetic result.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum DecimalOperationError {
    Overflow,
    Underflow,
    FractionalPosition,
    PositionOutOfRange,
    IntConversionOutOfRange,
    FloatConversionOverflow,
    FloatConversionUnderflow,
}

impl fmt::Display for DecimalOperationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Overflow => "decimal overflow",
            Self::Underflow => "decimal underflow",
            Self::FractionalPosition => "position must be exactly integral",
            Self::PositionOutOfRange => "position is outside the Int range",
            Self::IntConversionOutOfRange => "decimal conversion is outside the Int range",
            Self::FloatConversionOverflow => "decimal conversion overflows Float",
            Self::FloatConversionUnderflow => "decimal conversion underflows Float",
        })
    }
}

impl Error for DecimalOperationError {}

impl DecimalNumber {
    const ZERO: Self = Self {
        coefficient: 0,
        exponent: 0,
        negative: false,
    };

    /// Constructs a decimal from canonical parts, as used in typed transport.
    pub fn from_parts(
        negative: bool,
        coefficient: u128,
        exponent: i16,
    ) -> Result<Self, DecimalNumberError> {
        if coefficient == 0 {
            return if negative || exponent != 0 {
                Err(DecimalNumberError::NonCanonicalParts)
            } else {
                Ok(Self::ZERO)
            };
        }
        if coefficient >= COEFFICIENT_LIMIT {
            return Err(DecimalNumberError::PrecisionExceeded);
        }
        if coefficient.is_multiple_of(10) {
            return Err(DecimalNumberError::NonCanonicalParts);
        }
        let adjusted = i32::from(exponent) + digit_count(coefficient) as i32 - 1;
        if !(MIN_ADJUSTED..=MAX_ADJUSTED).contains(&adjusted) {
            return Err(DecimalNumberError::ExponentOutOfRange);
        }
        Ok(Self {
            coefficient,
            exponent,
            negative,
        })
    }

    #[must_use]
    pub const fn negative(self) -> bool {
        self.negative
    }
    #[must_use]
    pub const fn coefficient(self) -> u128 {
        self.coefficient
    }
    #[must_use]
    pub const fn exponent(self) -> i16 {
        self.exponent
    }

    fn adjusted(self) -> i32 {
        i32::from(self.exponent) + digit_count(self.coefficient) as i32 - 1
    }

    pub(crate) fn negated(self) -> Self {
        Self {
            negative: self.coefficient != 0 && !self.negative,
            ..self
        }
    }
}

impl FromStr for DecimalNumber {
    type Err = DecimalNumberError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match Kernel::new(&mut || Ok::<_, Infallible>(())).parse(text) {
            Ok(value) => Ok(value),
            Err(KernelError::Input(reason)) => Err(reason),
            Err(KernelError::Interrupted(never)) => match never {},
            _ => unreachable!("exact parsing only returns input errors"),
        }
    }
}

impl fmt::Display for DecimalNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.coefficient == 0 {
            return f.write_str("0");
        }
        if self.negative {
            f.write_str("-")?;
        }
        let digits = self.coefficient.to_string();
        let adjusted = self.adjusted();
        if !(-6..=33).contains(&adjusted) {
            f.write_str(&digits[..1])?;
            if digits.len() > 1 {
                write!(f, ".{}", &digits[1..])?;
            }
            return write!(f, "e{adjusted}");
        }
        let point = adjusted + 1;
        if point <= 0 {
            f.write_str("0.")?;
            for _ in point..0 {
                f.write_str("0")?;
            }
            f.write_str(&digits)
        } else if point as usize >= digits.len() {
            f.write_str(&digits)?;
            for _ in digits.len()..point as usize {
                f.write_str("0")?;
            }
            Ok(())
        } else {
            let (whole, fraction) = digits.split_at(point as usize);
            write!(f, "{whole}.{fraction}")
        }
    }
}

impl fmt::Debug for DecimalNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Ord for DecimalNumber {
    fn cmp(&self, other: &Self) -> Ordering {
        if self.negative != other.negative {
            return other.negative.cmp(&self.negative);
        }
        let order = compare_magnitudes(
            self.coefficient,
            i32::from(self.exponent),
            other.coefficient,
            i32::from(other.exponent),
        );
        if self.negative {
            order.reverse()
        } else {
            order
        }
    }
}

impl PartialOrd for DecimalNumber {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn digit_count(value: u128) -> usize {
    value.checked_ilog10().map_or(1, |n| n as usize + 1)
}

fn compare_magnitudes(a: u128, ae: i32, b: u128, be: i32) -> Ordering {
    if a == 0 || b == 0 {
        return a.cmp(&b);
    }
    let (al, bl) = (digit_count(a), digit_count(b));
    (ae + al as i32).cmp(&(be + bl as i32)).then_with(|| {
        let width = al.max(bl);
        (a * 10_u128.pow((width - al) as u32)).cmp(&(b * 10_u128.pow((width - bl) as u32)))
    })
}

fn exact_parts(
    negative: bool,
    coefficient: u128,
    exponent: i32,
) -> Result<DecimalNumber, DecimalNumberError> {
    let exponent = i16::try_from(exponent).map_err(|_| DecimalNumberError::ExponentOutOfRange)?;
    DecimalNumber::from_parts(negative, coefficient, exponent)
}

/// Internal errors retain interruption independently of numeric failure.
#[derive(Debug)]
pub(crate) enum KernelError<E> {
    Interrupted(E),
    Input(DecimalNumberError),
    Operation(DecimalOperationError),
    DivisionByZero,
}

/// Existing scalar integral rounding operations.
#[derive(Clone, Copy)]
pub(crate) enum IntegralRounding {
    Floor,
    Ceil,
    Round,
}

impl<E> From<DecimalNumberError> for KernelError<E> {
    fn from(reason: DecimalNumberError) -> Self {
        Self::Input(reason)
    }
}
impl<E> From<DecimalOperationError> for KernelError<E> {
    fn from(reason: DecimalOperationError) -> Self {
        Self::Operation(reason)
    }
}

/// Calls the owning analysis or evaluator control before each started chunk.
/// Pure operations use an infallible callback.
pub(crate) struct Kernel<'a, E> {
    poll: &'a mut dyn FnMut() -> Result<(), E>,
    remaining: usize,
    #[cfg(test)]
    work_units: usize,
    #[cfg(test)]
    peak_scratch: usize,
}

type ResultOf<T, E> = Result<T, KernelError<E>>;

impl<'a, E> Kernel<'a, E> {
    pub(crate) fn new(poll: &'a mut dyn FnMut() -> Result<(), E>) -> Self {
        Self {
            poll,
            remaining: 0,
            #[cfg(test)]
            work_units: 0,
            #[cfg(test)]
            peak_scratch: 0,
        }
    }

    fn work(&mut self) -> ResultOf<(), E> {
        if self.remaining == 0 {
            (self.poll)().map_err(KernelError::Interrupted)?;
            self.remaining = WORK_CHUNK;
        }
        self.remaining -= 1;
        #[cfg(test)]
        {
            self.work_units += 1;
        }
        Ok(())
    }

    fn scratch(&mut self, bytes: usize) {
        assert!(bytes <= 64 * 1024);
        #[cfg(test)]
        {
            self.peak_scratch = self.peak_scratch.max(bytes);
        }
    }

    fn normalize(
        &mut self,
        negative: bool,
        mut coefficient: u128,
        mut exponent: i32,
    ) -> ResultOf<DecimalNumber, E> {
        if coefficient == 0 {
            return Ok(DecimalNumber::ZERO);
        }
        while coefficient.is_multiple_of(10) {
            self.work()?;
            coefficient /= 10;
            exponent += 1;
        }
        let adjusted = exponent + digit_count(coefficient) as i32 - 1;
        if adjusted < MIN_ADJUSTED {
            return Err(DecimalOperationError::Underflow.into());
        }
        if adjusted > MAX_ADJUSTED {
            return Err(DecimalOperationError::Overflow.into());
        }
        debug_assert!(coefficient < COEFFICIENT_LIMIT);
        Ok(DecimalNumber {
            coefficient,
            exponent: exponent as i16,
            negative,
        })
    }

    pub(crate) fn int_to_decimal(&mut self, value: i64) -> ResultOf<DecimalNumber, E> {
        self.work()?;
        self.normalize(value < 0, u128::from(value.unsigned_abs()), 0)
    }

    /// Exact signed decimal text, shared by source, data and task input.
    pub(crate) fn parse(&mut self, text: &str) -> ResultOf<DecimalNumber, E> {
        if text.len() > TOKEN_LIMIT {
            return Err(DecimalNumberError::TokenTooLong.into());
        }
        let bytes = text.as_bytes();
        let mut index = 0;
        let negative = bytes.first() == Some(&b'-');
        if matches!(bytes.first(), Some(b'+' | b'-')) {
            self.work()?;
            index += 1;
        }
        let mut coefficient = 0_u128;
        let mut significant = 0_usize;
        let mut last_nonzero = 0_usize;
        let mut fraction = 0_i32;
        let mut point = false;
        let mut before = 0;
        while let Some(&byte) = bytes.get(index) {
            self.work()?;
            if byte == b'.' && !point && before > 0 {
                point = true;
            } else if byte.is_ascii_digit() {
                if point {
                    fraction += 1;
                } else {
                    before += 1;
                }
                if significant != 0 || byte != b'0' {
                    significant += 1;
                    if significant <= PRECISION {
                        coefficient = coefficient * 10 + u128::from(byte - b'0');
                    }
                    if byte != b'0' {
                        last_nonzero = significant;
                    }
                }
            } else {
                break;
            }
            index += 1;
        }
        if before == 0 || (point && fraction == 0) {
            return Err(DecimalNumberError::InvalidSyntax.into());
        }
        let mut exponent = 0_i32;
        if matches!(bytes.get(index), Some(b'e' | b'E')) {
            index += 1;
            let exp_negative = bytes.get(index) == Some(&b'-');
            if matches!(bytes.get(index), Some(b'+' | b'-')) {
                self.work()?;
                index += 1;
            }
            let start = index;
            while let Some(&byte) = bytes.get(index) {
                self.work()?;
                if !byte.is_ascii_digit() {
                    break;
                }
                // A larger exponent cannot be brought into range by any admitted mantissa.
                exponent = (exponent * 10 + i32::from(byte - b'0')).min(20_000);
                index += 1;
            }
            if index == start {
                return Err(DecimalNumberError::InvalidSyntax.into());
            }
            if exp_negative {
                exponent = -exponent;
            }
        }
        if index != bytes.len() {
            return Err(DecimalNumberError::InvalidSyntax.into());
        }
        if significant == 0 {
            return Ok(DecimalNumber::ZERO);
        }
        if last_nonzero > PRECISION {
            return Err(DecimalNumberError::PrecisionExceeded.into());
        }
        coefficient /= 10_u128.pow((significant.min(PRECISION) - last_nonzero) as u32);
        exponent += (significant - last_nonzero) as i32 - fraction;
        Ok(exact_parts(negative, coefficient, exponent)?)
    }

    /// Exact source integer construction, including radix prefixes.
    pub(crate) fn parse_source(&mut self, text: &str) -> ResultOf<DecimalNumber, E> {
        if text.len() > TOKEN_LIMIT {
            return Err(DecimalNumberError::TokenTooLong.into());
        }
        let Some(radix) = (match text.as_bytes().get(..2) {
            Some(b"0x" | b"0X") => Some(16),
            Some(b"0o" | b"0O") => Some(8),
            Some(b"0b" | b"0B") => Some(2),
            _ => None,
        }) else {
            return self.parse(text);
        };
        if text.len() == 2 {
            return Err(DecimalNumberError::InvalidSyntax.into());
        }
        self.work()?;
        self.work()?;
        // Four radix digits fit in at most five decimal digits.
        let capacity = ((text.len() - 2).div_ceil(4) * 5).div_ceil(9);
        let mut magnitude = Limbs::from_u128(0, capacity, self)?;
        let mut factor = 1_u32;
        let mut chunk = 0_u32;
        for byte in text.bytes().skip(2) {
            self.work()?;
            let digit = char::from(byte)
                .to_digit(radix)
                .ok_or(DecimalNumberError::InvalidSyntax)?;
            if factor > (LIMB_BASE as u32 - 1) / radix {
                magnitude.multiply_add(factor, chunk, self)?;
                factor = 1;
                chunk = 0;
            }
            factor *= radix;
            chunk = chunk * radix + digit;
        }
        magnitude.multiply_add(factor, chunk, self)?;
        let digits = magnitude.digits(self)?;
        let mut low = 0;
        while low < digits.len() && digits[low] == 0 {
            self.work()?;
            low += 1;
        }
        if digits.len() - low > PRECISION {
            return Err(DecimalNumberError::PrecisionExceeded.into());
        }
        let coefficient = self.read_digits(&digits[low..])?;
        Ok(exact_parts(false, coefficient, low as i32)?)
    }

    fn read_digits(&mut self, digits: &[u8]) -> ResultOf<u128, E> {
        let mut coefficient = 0;
        for digit in digits.iter().rev() {
            self.work()?;
            coefficient = coefficient * 10 + u128::from(*digit);
        }
        Ok(coefficient)
    }

    fn rounded(
        &mut self,
        negative: bool,
        digits: &[u8],
        exponent: i32,
    ) -> ResultOf<DecimalNumber, E> {
        let mut high = digits.len();
        while high > 0 && digits[high - 1] == 0 {
            self.work()?;
            high -= 1;
        }
        if high == 0 {
            return Ok(DecimalNumber::ZERO);
        }
        let discarded = high.saturating_sub(PRECISION);
        let mut coefficient = self.read_digits(&digits[discarded..high])?;
        if discarded > 0 {
            self.work()?;
            let guard = digits[discarded - 1];
            let mut sticky = false;
            if guard == 5 && coefficient.is_multiple_of(2) {
                for &digit in &digits[..discarded - 1] {
                    self.work()?;
                    if digit != 0 {
                        sticky = true;
                        break;
                    }
                }
            }
            if guard > 5 || (guard == 5 && (sticky || !coefficient.is_multiple_of(2))) {
                coefficient += 1;
            }
        }
        self.normalize(negative, coefficient, exponent + discarded as i32)
    }

    pub(crate) fn add(&mut self, a: DecimalNumber, b: DecimalNumber) -> ResultOf<DecimalNumber, E> {
        self.work()?;
        if a.coefficient == 0 {
            return Ok(b);
        }
        if b.coefficient == 0 {
            return Ok(a);
        }
        self.aligned(
            a.negative,
            (a.coefficient, i32::from(a.exponent)),
            b.negative,
            (b.coefficient, i32::from(b.exponent)),
        )
    }

    fn aligned(
        &mut self,
        mut negative: bool,
        mut left: (u128, i32),
        b_negative: bool,
        mut right: (u128, i32),
    ) -> ResultOf<DecimalNumber, E> {
        let subtract = negative != b_negative;
        if subtract {
            match compare_magnitudes(left.0, left.1, right.0, right.1) {
                Ordering::Equal => return Ok(DecimalNumber::ZERO),
                Ordering::Less => {
                    std::mem::swap(&mut left, &mut right);
                    negative = b_negative;
                }
                Ordering::Greater => {}
            }
        }
        let (mut a, ae) = left;
        let (mut b, be) = right;
        let exponent = ae.min(be);
        let width = (ae - exponent + digit_count(a) as i32)
            .max(be - exponent + digit_count(b) as i32) as usize;
        // Both admitted magnitudes and their carry fit the fixed scalar bound.
        assert!(width < MAGNITUDE_DIGITS);
        let mut digits = Vec::with_capacity(width + 1);
        self.scratch(digits.capacity());
        let mut carry = 0_i8;
        for index in 0..width {
            self.work()?;
            let position = exponent + index as i32;
            let ad = if position >= ae {
                let d = a % 10;
                a /= 10;
                d as i8
            } else {
                0
            };
            let bd = if position >= be {
                let d = b % 10;
                b /= 10;
                d as i8
            } else {
                0
            };
            let sum = if subtract {
                ad - bd + carry
            } else {
                ad + bd + carry
            };
            digits.push(sum.rem_euclid(10) as u8);
            carry = sum.div_euclid(10);
        }
        if carry != 0 {
            debug_assert_eq!(carry, 1);
            self.work()?;
            digits.push(carry as u8);
        }
        self.rounded(negative, &digits, exponent)
    }

    pub(crate) fn multiply(
        &mut self,
        a: DecimalNumber,
        b: DecimalNumber,
    ) -> ResultOf<DecimalNumber, E> {
        self.work()?;
        if a.coefficient == 0 || b.coefficient == 0 {
            return Ok(DecimalNumber::ZERO);
        }
        let mut digits = [0_u8; PRECISION * 2];
        self.scratch(digits.len());
        let mut left = a.coefficient;
        let mut index = 0;
        while left != 0 {
            let mut right = b.coefficient;
            let mut place = index;
            let mut carry = 0_u128;
            while right != 0 || carry != 0 {
                self.work()?;
                let product = (left % 10) * (right % 10) + u128::from(digits[place]) + carry;
                digits[place] = (product % 10) as u8;
                carry = product / 10;
                right /= 10;
                place += 1;
            }
            left /= 10;
            index += 1;
        }
        self.rounded(
            a.negative != b.negative,
            &digits,
            i32::from(a.exponent) + i32::from(b.exponent),
        )
    }

    pub(crate) fn divide(
        &mut self,
        a: DecimalNumber,
        b: DecimalNumber,
    ) -> ResultOf<DecimalNumber, E> {
        self.work()?;
        if b.coefficient == 0 {
            return Err(KernelError::DivisionByZero);
        }
        if a.coefficient == 0 {
            return Ok(DecimalNumber::ZERO);
        }
        let mut numerator = a.coefficient;
        let mut denominator = b.coefficient;
        let mut adjusted = digit_count(numerator) as i32 - digit_count(denominator) as i32;
        if adjusted >= 0 {
            denominator *= 10_u128.pow(adjusted as u32);
        } else {
            numerator *= 10_u128.pow((-adjusted) as u32);
        }
        if numerator < denominator {
            numerator *= 10;
            adjusted -= 1;
        }
        let mut coefficient = 0;
        for _ in 0..PRECISION {
            self.work()?;
            coefficient = coefficient * 10 + numerator / denominator;
            numerator = (numerator % denominator) * 10;
        }
        let remainder = numerator / 10;
        if remainder * 2 > denominator
            || (remainder * 2 == denominator && !coefficient.is_multiple_of(2))
        {
            coefficient += 1;
        }
        self.normalize(
            a.negative != b.negative,
            coefficient,
            i32::from(a.exponent) - i32::from(b.exponent) + adjusted - (PRECISION as i32 - 1),
        )
    }

    pub(crate) fn remainder(
        &mut self,
        a: DecimalNumber,
        b: DecimalNumber,
    ) -> ResultOf<DecimalNumber, E> {
        self.work()?;
        if b.coefficient == 0 {
            return Err(KernelError::DivisionByZero);
        }
        if a.coefficient == 0 {
            return Ok(DecimalNumber::ZERO);
        }
        let ae = i32::from(a.exponent);
        let be = i32::from(b.exponent);
        let (remainder, exponent) =
            if compare_magnitudes(a.coefficient, ae, b.coefficient, be).is_lt() {
                (a.coefficient, ae)
            } else if ae >= be {
                let mut remainder = a.coefficient % b.coefficient;
                let mut scale = ae - be;
                while scale > 0 && remainder != 0 {
                    self.work()?;
                    let chunk = scale.min(4);
                    remainder = remainder * 10_u128.pow(chunk as u32) % b.coefficient;
                    scale -= chunk;
                }
                (remainder, be)
            } else {
                // Magnitude comparison proved that the aligned denominator fits.
                (
                    a.coefficient % (b.coefficient * 10_u128.pow((be - ae) as u32)),
                    ae,
                )
            };
        if remainder == 0 || a.negative == b.negative {
            return self.normalize(b.negative, remainder, exponent);
        }
        self.aligned(
            b.negative,
            (b.coefficient, be),
            !b.negative,
            (remainder, exponent),
        )
    }

    pub(crate) fn integral(
        &mut self,
        value: DecimalNumber,
        rounding: IntegralRounding,
    ) -> ResultOf<DecimalNumber, E> {
        self.work()?;
        if value.exponent >= 0 {
            return Ok(value);
        }
        let places = u32::from(value.exponent.unsigned_abs());
        let (whole, half_or_more) = if places > PRECISION as u32 {
            (0, false)
        } else {
            let divisor = 10_u128.pow(places);
            (
                value.coefficient / divisor,
                value.coefficient % divisor >= divisor / 2,
            )
        };
        // A canonical nonzero Number with a negative stored exponent always
        // has a nonzero fractional part.
        let increment = match rounding {
            IntegralRounding::Floor => value.negative,
            IntegralRounding::Ceil => !value.negative,
            IntegralRounding::Round => half_or_more,
        };
        self.normalize(value.negative, whole + u128::from(increment), 0)
    }

    /// Correctly rounded square root of an admitted nonnegative Number.
    pub(crate) fn sqrt(&mut self, value: DecimalNumber) -> ResultOf<DecimalNumber, E> {
        debug_assert!(!value.negative);
        self.work()?;
        if value.coefficient == 0 {
            return Ok(DecimalNumber::ZERO);
        }
        let exponent = value.adjusted().div_euclid(2) - (PRECISION as i32 - 1);
        let scale = i32::from(value.exponent) - 2 * exponent;
        // Scaling positions the root at 34 digits. The integer radicand has
        // exactly 67 or 68 digits, independently of the source exponent.
        let mut digits = [0_u8; PRECISION * 2];
        self.scratch(digits.len());
        let mut coefficient = value.coefficient;
        let mut index = scale as usize;
        while coefficient != 0 {
            self.work()?;
            digits[index] = (coefficient % 10) as u8;
            coefficient /= 10;
            index += 1;
        }
        let mut root = 0_u128;
        let mut remainder = 0_u128;
        for pair in digits.as_chunks::<2>().0.iter().rev() {
            self.work()?;
            remainder = remainder * 100 + u128::from(pair[1]) * 10 + u128::from(pair[0]);
            // Before appending a digit, remainder < 100 * (2 * root + 1).
            // Both the trial product and remainder fit u128 for a 34-digit root.
            let mut digit = 9_u128;
            loop {
                self.work()?;
                let trial = (20 * root + digit) * digit;
                if trial <= remainder {
                    remainder -= trial;
                    break;
                }
                digit -= 1;
            }
            root = root * 10 + digit;
        }
        // The midpoint squared is root² + root + 1/4. The exact integer
        // remainder cannot equal the fractional midpoint, so no tie is lost.
        if remainder > root {
            root += 1;
        }
        self.normalize(false, root, exponent)
    }

    pub(crate) fn decimal_to_int(&mut self, value: DecimalNumber, exact: bool) -> ResultOf<i64, E> {
        self.work()?;
        if exact && value.exponent < 0 {
            return Err(DecimalOperationError::FractionalPosition.into());
        }
        let magnitude = if value.exponent < 0 {
            let places = u32::from(value.exponent.unsigned_abs());
            if places >= PRECISION as u32 {
                Some(0)
            } else {
                Some(value.coefficient / 10_u128.pow(places))
            }
        } else if value.adjusted() > 18 {
            None
        } else {
            Some(value.coefficient * 10_u128.pow(value.exponent as u32))
        };
        let converted = magnitude.and_then(|m| {
            let signed = if value.negative {
                -(m as i128)
            } else {
                m as i128
            };
            i64::try_from(signed).ok()
        });
        converted.ok_or_else(|| {
            if exact {
                DecimalOperationError::PositionOutOfRange.into()
            } else {
                DecimalOperationError::IntConversionOutOfRange.into()
            }
        })
    }

    pub(crate) fn decimal_to_float(&mut self, value: DecimalNumber) -> ResultOf<FiniteFloat, E> {
        self.work()?;
        let text = value.to_string();
        self.scratch(text.capacity());
        for _ in text.bytes() {
            self.work()?;
        }
        let binary: f64 = text.parse().expect("canonical finite decimal syntax");
        if binary == 0.0 && value.coefficient != 0 {
            return Err(DecimalOperationError::FloatConversionUnderflow.into());
        }
        FiniteFloat::new(binary).map_err(|_| DecimalOperationError::FloatConversionOverflow.into())
    }

    fn binary_digits(&mut self, value: FiniteFloat) -> ResultOf<(bool, Vec<u8>, i32), E> {
        self.work()?;
        let bits = value.get().to_bits();
        let negative = bits >> 63 != 0;
        let biased = ((bits >> 52) & 0x7ff) as i32;
        let mut significand = bits & ((1 << 52) - 1);
        if biased != 0 {
            significand |= 1 << 52;
        }
        if significand == 0 {
            return Ok((false, vec![], 0));
        }
        let binary_exponent = biased.max(1) - 1023 - 52;
        // The exact decimal expansion of binary64 requires at most 768 digits.
        let mut magnitude = Limbs::from_u128(u128::from(significand), 768_usize.div_ceil(9), self)?;
        let (factor, mut power, chunk) = if binary_exponent < 0 {
            (5_u32, -binary_exponent, 12)
        } else {
            (2, binary_exponent, 29)
        };
        while power > 0 {
            let count = power.min(chunk);
            magnitude.multiply_add(factor.pow(count as u32), 0, self)?;
            power -= count;
        }
        Ok((negative, magnitude.digits(self)?, binary_exponent.min(0)))
    }

    pub(crate) fn float_to_decimal(&mut self, value: FiniteFloat) -> ResultOf<DecimalNumber, E> {
        let (negative, digits, exponent) = self.binary_digits(value)?;
        self.rounded(negative, &digits, exponent)
    }

    pub(crate) fn compare_float(
        &mut self,
        value: DecimalNumber,
        float: FiniteFloat,
    ) -> ResultOf<Ordering, E> {
        let (negative, digits, exponent) = self.binary_digits(float)?;
        if value.negative != negative {
            return Ok(negative.cmp(&value.negative));
        }
        let mut order = if digits.is_empty() || value.coefficient == 0 {
            (value.coefficient != 0).cmp(&!digits.is_empty())
        } else {
            let width = digit_count(value.coefficient);
            let mut order = value.adjusted().cmp(&(digits.len() as i32 + exponent - 1));
            if order == Ordering::Equal {
                let mut divisor = 10_u128.pow((width - 1) as u32);
                for index in 0..width.max(digits.len()) {
                    self.work()?;
                    let decimal_digit =
                        (value.coefficient.checked_div(divisor).unwrap_or(0) % 10) as u8;
                    let binary_digit = digits.len().checked_sub(index + 1).map_or(0, |i| digits[i]);
                    order = decimal_digit.cmp(&binary_digit);
                    if order != Ordering::Equal {
                        break;
                    }
                    divisor /= 10;
                }
            }
            order
        };
        if negative {
            order = order.reverse();
        }
        Ok(order)
    }
}

// Only radix conversion and exact binary expansion need growing magnitudes.
// A limb holds nine decimal digits, and no operation stores a large quotient.
struct Limbs(Vec<u32>);

impl Limbs {
    fn from_u128<E>(
        mut value: u128,
        capacity: usize,
        kernel: &mut Kernel<'_, E>,
    ) -> ResultOf<Self, E> {
        assert!(capacity * 9 <= MAGNITUDE_DIGITS);
        let mut limbs = Vec::with_capacity(capacity);
        kernel.scratch(limbs.capacity() * size_of::<u32>());
        while value != 0 {
            kernel.work()?;
            assert!(limbs.len() < capacity);
            limbs.push((value % u128::from(LIMB_BASE)) as u32);
            value /= u128::from(LIMB_BASE);
        }
        Ok(Self(limbs))
    }

    fn multiply_add<E>(
        &mut self,
        multiplier: u32,
        addend: u32,
        kernel: &mut Kernel<'_, E>,
    ) -> ResultOf<(), E> {
        let mut carry = u64::from(addend);
        for limb in &mut self.0 {
            kernel.work()?;
            let value = u64::from(*limb) * u64::from(multiplier) + carry;
            *limb = (value % LIMB_BASE) as u32;
            carry = value / LIMB_BASE;
        }
        if carry != 0 {
            kernel.work()?;
            assert!(self.0.len() < self.0.capacity());
            self.0.push(carry as u32);
        }
        Ok(())
    }

    fn digits<E>(&self, kernel: &mut Kernel<'_, E>) -> ResultOf<Vec<u8>, E> {
        let mut digits = Vec::with_capacity(self.0.len() * 9);
        kernel.scratch(self.0.capacity() * size_of::<u32>() + digits.capacity());
        for &limb in &self.0 {
            let mut value = limb;
            for _ in 0..9 {
                kernel.work()?;
                digits.push((value % 10) as u8);
                value /= 10;
            }
        }
        while digits.last() == Some(&0) {
            kernel.work()?;
            digits.pop();
        }
        Ok(digits)
    }
}

#[cfg(test)]
#[path = "decimal/tests.rs"]
mod tests;
