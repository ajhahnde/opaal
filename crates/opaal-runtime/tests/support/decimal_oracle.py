#!/usr/bin/env python3
"""Generate deterministic decimal kernel vectors using exact Python rationals."""

import fractions
import math
import random
import struct
import sys

sys.set_int_max_str_digits(0)
Fraction = fractions.Fraction


def rounded(value):
    if not value:
        return "0"
    sign = "-" if value < 0 else ""
    n, d = abs(value).as_integer_ratio()
    adjusted = len(str(n)) - len(str(d))
    if Fraction(n, d) < Fraction(10) ** adjusted:
        adjusted -= 1
    scale = adjusted - 33
    scaled = Fraction(n, d) / (Fraction(10) ** scale)
    coefficient, remainder = divmod(scaled.numerator, scaled.denominator)
    if 2 * remainder > scaled.denominator or (
        2 * remainder == scaled.denominator and coefficient % 2
    ):
        coefficient += 1
    if coefficient == 10**34:
        adjusted += 1
    if adjusted > 6144:
        return "Overflow"
    if adjusted < -6143:
        return "Underflow"
    while coefficient % 10 == 0:
        coefficient //= 10
        scale += 1
    return f"{sign}{coefficient}e{scale}"


def vector(op, left, right, expected):
    print(op, left, right, expected, sep="\t")


def arithmetic(left, right):
    a, b = Fraction(left), Fraction(right)
    for op, value in [
        ("+", a + b),
        ("-", a - b),
        ("*", a * b),
    ]:
        vector(op, left, right, rounded(value))
    for op in ("/", "%"):
        if not b:
            answer = "DivisionByZero"
        else:
            answer = rounded(a / b if op == "/" else a - b * (a // b))
        vector(op, left, right, answer)
    vector("cmp", left, right, (a > b) - (a < b))


def float_bits(value):
    return f"{struct.unpack('>Q', struct.pack('>d', value))[0]:016x}"


def float_vectors(text, bits):
    value = Fraction(text)
    binary = struct.unpack(">d", bits.to_bytes(8, "big"))[0]
    if not math.isfinite(binary):
        return
    exact = Fraction(binary)
    hex_bits = f"{bits:016x}"
    vector("from_float", hex_bits, "-", rounded(exact))
    vector("cmp_float", text, hex_bits, (value > exact) - (value < exact))
    try:
        converted = float(value)
    except OverflowError:
        answer = "FloatConversionOverflow"
    else:
        if not math.isfinite(converted):
            answer = "FloatConversionOverflow"
        elif converted == 0 and value:
            answer = "FloatConversionUnderflow"
        else:
            answer = float_bits(converted)
    vector("to_float", text, "-", answer)


def scalar_math(text):
    value = Fraction(text)
    vector("floor", text, "-", rounded(Fraction(math.floor(value))))
    vector("ceil", text, "-", rounded(Fraction(math.ceil(value))))
    nearest = int(abs(value) + Fraction(1, 2))
    vector("round", text, "-", rounded(Fraction(-nearest if value < 0 else nearest)))
    if value < 0:
        return
    if not value:
        vector("sqrt", text, "-", "0")
        return
    n, d = value.as_integer_ratio()
    adjusted = len(str(n)) - len(str(d))
    if value < Fraction(10) ** adjusted:
        adjusted -= 1
    scale = adjusted // 2 - 33
    scaled = value / Fraction(10) ** (2 * scale)
    root = math.isqrt(scaled.numerator // scaled.denominator)
    midpoint = (2 * root + 1) ** 2 * scaled.denominator
    four_times_value = 4 * scaled.numerator
    if four_times_value > midpoint or (four_times_value == midpoint and root % 2):
        root += 1
    vector("sqrt", text, "-", rounded(root * Fraction(10) ** scale))


def main():
    rng = random.Random(1140)
    print("# operation, left, right, expected (tab separated)")
    for a, b in [
        ("1", "1.0"), ("5", "2"), ("3.14", "5"), ("0.5", "0.5"),
        ("2", "3.5"), ("0.1", "0.2"), ("1", "3"), ("-1", "3"),
        ("1", "0"), ("0", "0"), ("-7", "3"), ("7", "-3"),
        ("1234567890123456789012345678901234", "0.5"),
        ("1234567890123456789012345678901235", "0.5"),
        ("9999999999999999999999999999999999", "0.5"),
        ("-1e-6143", "1e6144"), ("1e6144", "3e-6143"),
        ("9999999999999999999999999999999999e6111", "1e6111"),
        ("1000000000000000000000000000000001e-6176", "1e-6143"),
        ("9999999999999999999999999999999999e-6176", "1e-6143"),
        ("1e-6143", "0.9"), ("1e6144", "10"),
        ("1e-6143", "1e6144"), ("-1e6144", "1e6144"),
    ]:
        arithmetic(a, b)

    for radix in (bin, oct, hex):
        for power in (34, 100, 1000):
            vector("radix", radix(10**power), "-", f"1e{power}")

    def number(exponent):
        coefficient = rng.randrange(1, 10 ** rng.randrange(1, 35))
        return f"{rng.choice(['', '-'])}{coefficient}e{exponent}"

    for _ in range(100):
        exponent = rng.randrange(-6143, 6112)
        other = rng.choice([exponent, exponent + rng.randrange(-33, 34), rng.randrange(-6110, 6080)])
        other = min(6111, max(-6143, other))
        arithmetic(number(exponent), number(other))

    for text, bits in [
        ("0", 0x8000000000000000), ("0.1", 0x3FB999999999999A),
        ("0.5", 0x3FE0000000000000), ("-0.1", 0xBFB999999999999A),
        ("9007199254740993", 0x4340000000000000),
        ("9007199254740995", 0x4340000000000002),
        ("1e-6143", 1), ("1e6144", 0x7FEFFFFFFFFFFFFF),
        ("2.470328229206232720882843964341106e-324", 1),
        ("2.470328229206232720882843964341107e-324", 1),
        ("4.940656458412465441765687928682214e-324", 1),
        ("2.2250738585072014e-308", 0x0010000000000000),
        ("1.7976931348623157e308", 0x7FEFFFFFFFFFFFFF),
        ("1.7976931348623159e308", 0x7FEFFFFFFFFFFFFF),
        ("1.000000000000000111022302462515654", 0x3FF0000000000000),
        ("1.000000000000000111022302462515655", 0x3FF0000000000000),
    ]:
        float_vectors(text, bits)
    for _ in range(120):
        bits = rng.getrandbits(64)
        binary = struct.unpack(">d", bits.to_bytes(8, "big"))[0]
        if math.isfinite(binary):
            float_vectors(rounded(Fraction(binary)), bits)
        float_vectors(number(rng.randrange(-350, 310)), bits)

    for text in [
        "0", "1", "2", "4", "0.25", "0.5", "-0.5", "1.5", "-1.5", "7.01", "-7.01",
        "0.4999999999999999999999999999999999", "0.5000000000000000000000000000000001",
        "1e-6143", "-1e-6143", "1e6144", "9999999999999999999999999999999999e6111",
        "9999999999999999999999999999999999e-34", "1.000000000000000000000000000000001",
        "9999999999999999999999999999999999", "1000000000000000000000000000000001",
    ]:
        scalar_math(text)
    for _ in range(200):
        scalar_math(number(rng.randrange(-6143, 6112)))


if __name__ == "__main__":
    main()
