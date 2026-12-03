//! The float functions `core` does not have.
//!
//! `sqrt`, `exp`, `powf` and `sin_cos` are the standard library's, because
//! on most targets they call the platform's maths library. A unikernel has
//! none, so without the `std` feature they come from `libm`, a port of
//! musl's in Rust. Only the norms, the softmax, the gate and the rotation use
//! them — the width of the model per token, not its parameters — so where
//! they come from does not show in a token's cost.

#[cfg(feature = "std")]
mod imp {
    pub fn sqrt(x: f32) -> f32 {
        x.sqrt()
    }
    pub fn exp(x: f32) -> f32 {
        x.exp()
    }
    pub fn powf(x: f32, y: f32) -> f32 {
        x.powf(y)
    }
    pub fn sin_cos(x: f32) -> (f32, f32) {
        x.sin_cos()
    }
    pub fn round(x: f32) -> f32 {
        x.round()
    }
}

#[cfg(not(feature = "std"))]
mod imp {
    pub fn sqrt(x: f32) -> f32 {
        libm::sqrtf(x)
    }
    pub fn exp(x: f32) -> f32 {
        libm::expf(x)
    }
    pub fn powf(x: f32, y: f32) -> f32 {
        libm::powf(x, y)
    }
    pub fn sin_cos(x: f32) -> (f32, f32) {
        libm::sincosf(x)
    }
    pub fn round(x: f32) -> f32 {
        libm::roundf(x)
    }
}

pub use imp::{exp, powf, round, sin_cos, sqrt};
