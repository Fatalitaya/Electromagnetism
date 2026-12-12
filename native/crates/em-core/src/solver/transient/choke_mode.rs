use std::sync::OnceLock;

fn flag(name: &str, cached: &'static OnceLock<bool>) -> bool {
    *cached.get_or_init(|| std::env::var(name).as_deref() == Ok("1"))
}

pub(crate) fn predicting() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    flag("EM_CHOKE_PREDICT", &ENABLED)
}

/// Mean of exp(-a*t) times cos(b*t) and sin(b*t) from 0 to h.
pub(super) fn harmonic_mean(decay: f64, omega: f64, h: f64) -> (f64, f64) {
    let x = -decay * h;
    let y = omega * h;
    if x.abs() + y.abs() < 1e-4 {
        let (mut re, mut im) = (1.0, 0.0);
        let (mut sum_re, mut sum_im) = (1.0, 0.0);
        for n in 2..=6 {
            (re, im) = ((x * re - y * im) / n as f64, (x * im + y * re) / n as f64);
            sum_re += re;
            sum_im += im;
        }
        return (sum_re, sum_im);
    }
    let re = x.exp_m1() - 2.0 * x.exp() * (0.5 * y).sin().powi(2);
    let im = x.exp() * y.sin();
    let denominator = x * x + y * y;
    (
        (x * re + y * im) / denominator,
        (x * im - y * re) / denominator,
    )
}
