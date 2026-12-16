use super::{PI, Phasor};

pub(super) struct PhaseWindow {
    start: f64,
    end: f64,
    pub(super) start_fundamental: (f64, f64),
    pub(super) end_fundamental: (f64, f64),
    start_second: (f64, f64),
    end_second: (f64, f64),
}

impl PhaseWindow {
    pub(super) fn new(start: f64, end: f64) -> Self {
        Self {
            start,
            end,
            start_fundamental: start.sin_cos(),
            end_fundamental: end.sin_cos(),
            start_second: (2. * start).sin_cos(),
            end_second: (2. * end).sin_cos(),
        }
    }
}

impl Phasor {
    pub(super) fn at(self, (sin, cos): (f64, f64)) -> f64 {
        self.real * cos - self.imaginary * sin
    }
    pub(super) fn peak(self) -> f64 {
        self.real.hypot(self.imaginary)
    }
    pub(super) fn matches_at(self, value: f64, phase: (f64, f64)) -> bool {
        (value - self.at(phase)).abs() <= self.continuity_limit()
    }
    pub(super) fn continuity_limit(self) -> f64 {
        1024.0 * f64::EPSILON * (1.0 + self.peak())
    }
    pub(super) fn minus(self, other: Self) -> Self {
        Self {
            real: self.real - other.real,
            imaginary: self.imaginary - other.imaginary,
        }
    }
    pub(super) fn integral(self, window: &PhaseWindow, omega: f64) -> f64 {
        let (sa, ca) = window.start_fundamental;
        let (sb, cb) = window.end_fundamental;
        (self.real * (sb - sa) + self.imaginary * (cb - ca)) / omega
    }
    pub(super) fn peak_phase(self) -> f64 {
        (-self.imaginary).atan2(self.real)
    }
    pub(super) fn window_peak(self, window: &PhaseWindow, peak: f64, amplitude: f64) -> f64 {
        if ((window.start - peak) / PI).ceil() <= ((window.end - peak) / PI).floor() {
            amplitude
        } else {
            self.at(window.start_fundamental)
                .abs()
                .max(self.at(window.end_fundamental).abs())
        }
    }
}

// Decompose the product of two fundamentals into DC, cos(2p) and sin(2p) terms.
#[derive(Clone, Copy, Default)]
pub(super) struct Power {
    pub(super) dc: f64,
    pub(super) cos: f64,
    pub(super) sin: f64,
}
impl Power {
    pub(super) fn product(a: Phasor, b: Phasor) -> Self {
        Self {
            dc: (a.real * b.real + a.imaginary * b.imaginary) * 0.5,
            cos: (a.real * b.real - a.imaginary * b.imaginary) * 0.5,
            sin: -(a.imaginary * b.real + a.real * b.imaginary) * 0.5,
        }
    }
    pub(super) fn add(&mut self, other: Self) {
        self.dc += other.dc;
        self.cos += other.cos;
        self.sin += other.sin;
    }
    fn segment_integral(
        self,
        span: f64,
        (sa, ca): (f64, f64),
        (sb, cb): (f64, f64),
        omega: f64,
    ) -> f64 {
        (self.dc * span + (self.cos * (sb - sa) - self.sin * (cb - ca)) * 0.5) / omega
    }
    pub(super) fn integral(self, window: &PhaseWindow, omega: f64) -> f64 {
        self.segment_integral(
            window.end - window.start,
            window.start_second,
            window.end_second,
            omega,
        )
    }
    pub(super) fn reversal_phases(self) -> Option<[f64; 2]> {
        let amplitude = self.cos.hypot(self.sin);
        (self.dc.abs() < amplitude).then(|| {
            let phi = self.sin.atan2(self.cos);
            let delta = (-self.dc / amplitude).acos();
            [(phi - delta) / 2., (phi + delta) / 2.]
        })
    }

    pub(super) fn positive_negative(
        self,
        window: &PhaseWindow,
        omega: f64,
        reversals: Option<[f64; 2]>,
    ) -> (f64, f64) {
        let Some(roots) = reversals else {
            let work = self.integral(window, omega);
            return (work.max(0.), (-work).max(0.));
        };
        let (a, b) = (window.start, window.end);
        // Each root repeats every half electrical cycle. Merge the two
        // sequences directly, retaining the same chronological quadrature.
        let mut cuts = roots.map(|root| root + ((a - root) / PI).ceil() * PI);
        let mut pos = 0.;
        let mut neg = 0.;
        let mut previous = (a, window.start_second);
        loop {
            let i = usize::from(cuts[0] > cuts[1]);
            let t = cuts[i];
            if t >= b {
                break;
            }
            cuts[i] += PI;
            if t > a {
                let second = (2. * t).sin_cos();
                let work = self.segment_integral(t - previous.0, previous.1, second, omega);
                pos += work.max(0.);
                neg += (-work).max(0.);
                previous = (t, second);
            }
        }
        let work = self.segment_integral(b - previous.0, previous.1, window.end_second, omega);
        (pos + work.max(0.), neg + (-work).max(0.))
    }
    // Solve τy′ + y = forcing exactly for a DC term plus a second harmonic.
    pub(super) fn filtered(self, old: f64, window: &PhaseWindow, omega: f64, tau: f64) -> f64 {
        let k = 2. * omega * tau;
        let c = (self.cos - k * self.sin) / (1. + k * k);
        let s = (self.sin + k * self.cos) / (1. + k * k);
        let particular = |(sin, cos)| self.dc + c * cos + s * sin;
        particular(window.end_second)
            + (old - particular(window.start_second))
                * (-(window.end - window.start) / (omega * tau)).exp()
    }
}
