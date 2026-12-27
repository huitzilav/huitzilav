// SPDX-License-Identifier: MPL-2.0
//! Arithmetic on a few samples at once, in a form that compilers turn into vector instructions.
use std::array::from_fn;
use std::ops::{Add, Mul, Neg, Sub};

#[derive(Clone, Copy)]
pub struct Lanes<const N: usize>(pub [f32; N]);
pub type Four = Lanes<4>;

impl<const N: usize> Add for Lanes<N> {
    type Output = Self;
    #[inline(always)]
    fn add(self, o: Self) -> Self {
        Self(from_fn(|i| self.0[i] + o.0[i]))
    }
}
impl<const N: usize> Sub for Lanes<N> {
    type Output = Self;
    #[inline(always)]
    fn sub(self, o: Self) -> Self {
        Self(from_fn(|i| self.0[i] - o.0[i]))
    }
}
impl<const N: usize> Mul for Lanes<N> {
    type Output = Self;
    #[inline(always)]
    fn mul(self, o: Self) -> Self {
        Self(from_fn(|i| self.0[i] * o.0[i]))
    }
}
impl<const N: usize> Neg for Lanes<N> {
    type Output = Self;
    #[inline(always)]
    fn neg(self) -> Self {
        Self(self.0.map(|x| -x))
    }
}
impl<const N: usize> Lanes<N> {
    #[inline(always)]
    pub fn scaled(self, by: f32) -> Self {
        Self(self.0.map(|x| x * by))
    }
    /// The group number `at`.
    #[inline(always)]
    pub fn read(from: &[f32], at: usize) -> Self {
        Self(from.as_chunks().0[at])
    }
}

#[derive(Clone, Copy)]
pub struct Complex<const N: usize> {
    pub re: Lanes<N>,
    pub im: Lanes<N>,
}
impl<const N: usize> Add for Complex<N> {
    type Output = Self;
    #[inline(always)]
    fn add(self, o: Self) -> Self {
        Self {
            re: self.re + o.re,
            im: self.im + o.im,
        }
    }
}
impl<const N: usize> Sub for Complex<N> {
    type Output = Self;
    #[inline(always)]
    fn sub(self, o: Self) -> Self {
        Self {
            re: self.re - o.re,
            im: self.im - o.im,
        }
    }
}
impl<const N: usize> Mul for Complex<N> {
    type Output = Self;
    #[inline(always)]
    fn mul(self, o: Self) -> Self {
        Self {
            re: self.re * o.re - self.im * o.im,
            im: self.re * o.im + self.im * o.re,
        }
    }
}
impl<const N: usize> Complex<N> {
    #[inline(always)]
    pub fn scaled(self, by: f32) -> Self {
        Self {
            re: self.re.scaled(by),
            im: self.im.scaled(by),
        }
    }
}
