//! Two-terminal unknowns are `[va, vb, i_ab]`. The residual contains both terminal KCL contributions and the branch constraint. History comes from accepted state.

use super::{DeviceModel, Evaluation, ResidualUnit};
use em_protocol::contract::{Diagnostic, Status};

#[derive(Clone, Debug, PartialEq)]
pub enum Element {
    ControlledGain {
        full_scale: f64,
        bias: f64,
        span: f64,
    },
    IdealTransformer {
        gain: f64,
    },
    AntennaPair {
        siemens: f64,
        coupling: f64,
    },
    Broadcast(super::broadcast::Station),
    FieldAcShaft {
        k: f64,
        omega: f64,
        pole_pairs: f64,
        phase: f64,
    },
    /// An ideal current sensor reads field excitation. Explicit winding inductances store magnetic
    /// energy. The model neglects armature reaction.
    FieldShaft {
        k: f64,
        omega: f64,
    },
    RadioTransmitter {
        hertz: f64,
        phase: f64,
        audio: super::audio::Audio,
    },
    /// The carrier sets a bounded conversion ratio. The two electrical ports exchange power
    /// reciprocally.
    Mixer {
        hertz: f64,
        phase: f64,
        ratio: f64,
    },
    Audio(super::audio::Audio),
    /// Inject current for the prescribed lightning interval through an explicit return and channel
    /// impedance.
    Impulse {
        start: f64,
        peak: f64,
        rise: f64,
        fall: f64,
        ohms: f64,
        continuing: f64,
        duration: f64,
    },
    Regulator(super::regulator::Regulator),
    Arc(super::arc::Arc),
    TappedWire(super::tapped::TappedWire),
    Relay {
        coil_ohms: f64,
        closed_ohms: f64,
        /// Zero requests an ideal break. Positive values retain the finite leakage
        /// law used by saved relays until the next world parameter transaction.
        open_ohms: f64,
        pickup_volts: f64,
        dropout_volts: f64,
        inverted: bool,
        active: bool,
    },
    /// Windings on one device share an accepted rotor angle and apply their own fixed phase
    /// offsets.
    AcShaft {
        k: f64,
        omega: f64,
        pole_pairs: f64,
        phase: f64,
    },
    /// Port order is output +/−, then buffer +/−. The conversion ratio stays finite at zero buffer
    /// voltage, and losses remain nonnegative.
    Converter {
        output_volts: f64,
        knee_volts: f64,
        efficiency: f64,
    },
    /// Port order is input, cell positive, cell negative. Conductance in each direction falls to
    /// zero at its charge limit. Separate branches model capacitance, copper and polarization
    /// impedance.
    BatteryContact {
        ohms: f64,
        full_volts: f64,
        taper_volts: f64,
    },
    /// At prescribed shaft speed, v_ab = k·ω and delivered torque = k·i_ab, including at stall.
    /// Separate branches model winding inductance and copper loss.
    ShaftBoundary {
        newton_metres_per_ampere: f64,
        radians_per_second: f64,
    },
    /// Port order is input, voltage reference, output. The reference draws no current. The reading
    /// is (Vin−Vref)·Iin, while the contact dissipates I²R.
    Meter {
        ohms: f64,
    },
    Rectifier(super::rectifier::Rectifier),
    Insulation(super::rectifier::Insulation),
    ThermalResistor(super::thermal::ThermalResistor),
    Windings(super::windings::Windings),
    Bipolar(super::bipolar::Bipolar),
    Mosfet(super::mosfet::Mosfet),
    Resistor {
        ohms: f64,
    },
    DcVoltageSource {
        volts: f64,
    },
    Capacitor {
        farads: f64,
    },
    Inductor {
        henries: f64,
    },
    /// Fixed-temperature Shockley junction. Vt includes the ideality factor.
    Diode {
        saturation_amperes: f64,
        thermal_volts: f64,
        junction_farads: f64,
    },
    /// Configuration sets frequency and initial phase. The session retains phase as time advances.
    SineVoltageSource {
        offset: f64,
        peak: f64,
        hertz: f64,
        phase: f64,
    },
}

pub(crate) fn rejected(reason: &str) -> Diagnostic {
    Diagnostic {
        status: Status::Rejected,
        reason: reason.into(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InternalState {
    pub row: usize,
    pub unit: super::UnknownUnit,
    /// The affine thermal resistance remains evaluable at small positive candidate values.
    pub reconstruct_always: bool,
}

pub(crate) struct PassiveStamp {
    pub(crate) constraint: f64,
    pub(crate) derivatives: [f64; 3],
    pub(crate) charge: f64,
    pub(crate) charge_derivatives: [f64; 3],
    pub(crate) stored_joules: f64,
    pub(crate) dissipated_watts: f64,
}

pub(crate) fn meter_residual(ohms: f64, values: &[f64]) -> [f64; 5] {
    let [input, _, current, output, return_current] =
        [values[0], values[1], values[2], values[3], values[4]];
    [
        current,
        -current - return_current,
        input - output - ohms * current,
        return_current,
        current + return_current,
    ]
}

/// Conduction and its small-signal derivatives for a three-terminal
/// device. Columns are the main, common and control node potentials.
/// Linear terminal charges are stamped separately by the integrator.
pub(crate) struct Transport {
    pub main_amps: f64,
    pub control_amps: f64,
    pub main_siemens: [f64; 3],
    pub control_siemens: [f64; 3],
}

impl Transport {
    pub(crate) fn loss(&self, main_volts: f64, control_volts: f64) -> f64 {
        main_volts * self.main_amps + control_volts * self.control_amps
    }

    pub(crate) fn jacobian(&self) -> Vec<f64> {
        let mut jac = super::zero_jacobian(25);
        jac[2] = 1.;
        jac[7] = -1.;
        jac[9] = -1.;
        jac[12] = 1.;
        jac[19] = 1.;
        jac[24] = 1.;
        for (i, col) in [0, 1, 3].into_iter().enumerate() {
            jac[10 + col] = -self.main_siemens[i];
            jac[20 + col] = -self.control_siemens[i];
        }
        jac
    }
}

impl Element {
    /// Only called on validated models and local values in model order.
    pub(crate) fn transport(&self, values: &[f64]) -> Result<Transport, Diagnostic> {
        if let Self::Mosfet(model) = self {
            return Ok(model.transport(values));
        }
        if let Self::Bipolar(model) = self {
            return Ok(model.transport(values));
        }
        if let Self::BatteryContact {
            ohms,
            full_volts,
            taper_volts,
        } = *self
        {
            let u = values[0] - values[1];
            let cell = values[1] - values[3];
            let slope_magnitude = super::catalog::coefficients!(
                [ohms, taper_volts],
                (1.0 / taper_volts) / ohms,
                2,
                f64
            );
            let (fraction, slope) = if u >= 0.0 {
                ((full_volts - cell) / taper_volts, -slope_magnitude)
            } else {
                (cell / taper_volts, slope_magnitude)
            };
            let conductance = fraction.clamp(0.0, 1.0) / ohms;
            let dg = if fraction > 0.0 && fraction < 1.0 {
                slope
            } else {
                0.0
            };
            return Ok(Transport {
                main_amps: u * conductance,
                control_amps: 0.,
                main_siemens: [conductance, u * dg - conductance, -u * dg],
                control_siemens: [0.; 3],
            });
        }
        Err(rejected("Unsupported controlled transport model"))
    }

    /// Voltage-controlled electrical row with an independent downstream heat balance.
    pub(crate) fn junction_current(&self, volts: f64) -> Option<(f64, f64)> {
        match self {
            Self::Rectifier(m) => Some(m.characteristic(volts)),
            Self::Insulation(m) => Some(m.characteristic(volts)),
            _ => None,
        }
    }

    /// Scalar constitutive and storage row for an R, L, C or diode. Converged
    /// readings use the same law without assembling a local Jacobian.
    pub(crate) fn passive_stamp(
        &self,
        volts: f64,
        amps: f64,
    ) -> Option<Result<PassiveStamp, Diagnostic>> {
        let (constraint, derivatives, charge, charge_derivatives, stored_joules, dissipated_watts) =
            match *self {
                Self::Diode {
                    saturation_amperes,
                    thermal_volts,
                    junction_farads,
                } => {
                    let (excess, exponential) = super::junction_exponent(volts / thermal_volts);
                    let conduction = saturation_amperes * excess;
                    let conductance = saturation_amperes * exponential / thermal_volts;
                    if !conduction.is_finite() || !conductance.is_finite() {
                        return Some(Err(rejected("Diode exponential overflow")));
                    }
                    (
                        amps - conduction,
                        [-conductance, conductance, 1.0],
                        -junction_farads * volts,
                        [-junction_farads, junction_farads, 0.0],
                        0.5 * junction_farads * volts * volts,
                        volts * conduction,
                    )
                }
                Self::Resistor { ohms } => (
                    volts - ohms * amps,
                    [1.0, -1.0, -ohms],
                    0.0,
                    [0.0; 3],
                    0.0,
                    ohms * amps * amps,
                ),
                Self::Inductor { henries } => (
                    volts,
                    [1.0, -1.0, 0.0],
                    -henries * amps,
                    [0.0, 0.0, -henries],
                    0.5 * henries * amps * amps,
                    0.0,
                ),
                Self::Capacitor { farads } => (
                    amps,
                    [0.0, 0.0, 1.0],
                    -farads * volts,
                    [-farads, farads, 0.0],
                    0.5 * farads * volts * volts,
                    0.0,
                ),
                _ => return None,
            };
        Some(
            if [constraint, charge, stored_joules, dissipated_watts]
                .iter()
                .all(|x| x.is_finite())
            {
                Ok(PassiveStamp {
                    constraint,
                    derivatives,
                    charge,
                    charge_derivatives,
                    stored_joules,
                    dissipated_watts,
                })
            } else {
                Err(rejected("Non-finite constitutive evaluation"))
            },
        )
    }

    /// Union of static, storage, and initialization derivatives. Include
    /// coefficients that can vanish at a particular operating point.
    pub(crate) fn has_derivative(&self, row: usize, col: usize) -> bool {
        match self {
            Self::Windings(_) => match row {
                0 => col == 2,
                1 => matches!(col, 2 | 4 | 6),
                2 => matches!(col, 0 | 1 | 2 | 4),
                3 => col == 4,
                4 => matches!(col, 2 | 3 | 4 | 5),
                5 => col == 6,
                6 => matches!(col, 4 | 6),
                _ => false,
            },
            Self::Rectifier(_) | Self::Insulation(_) => match row {
                0 | 1 => col == 2,
                2 => col <= 2,
                3 => matches!(col, 0 | 1 | 3),
                _ => false,
            },
            Self::ThermalResistor(_) => match row {
                0 | 1 => col == 2,
                2 => true,
                3 => col >= 2,
                _ => false,
            },
            Self::AcShaft { .. }
            | Self::ShaftBoundary { .. }
            | Self::DcVoltageSource { .. }
            | Self::SineVoltageSource { .. } => {
                if row < 2 {
                    col == 2
                } else {
                    col < 2
                }
            }
            Self::Resistor { .. }
            | Self::Inductor { .. }
            | Self::Capacitor { .. }
            | Self::Diode { .. }
            | Self::Broadcast(_)
            | Self::Impulse { .. } => row == 2 || col == 2,
            Self::Audio(_) => row == 2 || col == 2,
            Self::Arc(_) => match row {
                0 | 1 => col == 2,
                2 => true,
                _ => matches!(col, 0 | 1 | 3),
            },
            Self::Bipolar(_)
            | Self::Mosfet(_)
            | Self::Meter { .. }
            | Self::BatteryContact { .. } => match row {
                0 => col == 2,
                1 => matches!(col, 2 | 4),
                2 => col <= 3,
                3 => col == 4,
                _ if matches!(self, Self::Meter { .. }) => matches!(col, 2 | 4),
                _ => matches!(col, 0 | 1 | 3 | 4),
            },
            Self::Regulator(_) => match row {
                0 => col == 2,
                1 => matches!(col, 2 | 4),
                2 => matches!(col, 0 | 1 | 3 | 5),
                3 => col == 4,
                4 => matches!(col, 2 | 4 | 5),
                _ => matches!(col, 0 | 1 | 5),
            },
            Self::FieldShaft { .. }
            | Self::FieldAcShaft { .. }
            | Self::Relay { .. }
            | Self::Converter { .. }
            | Self::Mixer { .. }
            | Self::RadioTransmitter { .. }
            | Self::IdealTransformer { .. }
            | Self::AntennaPair { .. }
            | Self::ControlledGain { .. } => match row {
                0 => col == 2,
                1 => col >= 2 && col % 2 == 0,
                6 => matches!(col, 4 | 6),
                8 | 10 => row == col,
                2 | 4 => !matches!(col, 6 | 8 | 10),
                _ => col == row + 1,
            },
            Self::TappedWire(wire) => {
                let temperature = 2 * wire.ports - 1;
                match row {
                    0 => col == 2,
                    1 => col >= 2 && col % 2 == 0,
                    r if r % 2 == 1 && r != temperature => col == r + 1,
                    _ => col == row || col == 0 || col % 2 == 1,
                }
            }
        }
    }

    pub(crate) fn shunt_conductance(&self) -> Option<f64> {
        match *self {
            Self::Resistor { ohms } if ohms > 0.0 && ohms.is_finite() => {
                let siemens = ohms.recip();
                siemens.is_finite().then_some(siemens)
            }
            _ => None,
        }
    }

    /// Declare the allowed AC bias conditions for each device model here.
    pub fn supports_stationary_ac_bias(&self) -> bool {
        match self {
            Self::Broadcast(_)
            | Self::Audio(_)
            | Self::Impulse { .. }
            | Self::SineVoltageSource { .. }
            | Self::AcShaft { .. }
            | Self::FieldAcShaft { .. }
            | Self::RadioTransmitter { .. }
            | Self::Mixer { .. } => false,
            Self::ControlledGain { .. }
            | Self::IdealTransformer { .. }
            | Self::AntennaPair { .. }
            | Self::FieldShaft { .. }
            | Self::Regulator(_)
            | Self::Arc(_)
            | Self::TappedWire(_)
            | Self::Relay { .. }
            | Self::Converter { .. }
            | Self::BatteryContact { .. }
            | Self::ShaftBoundary { .. }
            | Self::Meter { .. }
            | Self::Rectifier(_)
            | Self::Insulation(_)
            | Self::ThermalResistor(_)
            | Self::Windings(_)
            | Self::Bipolar(_)
            | Self::Mosfet(_)
            | Self::Resistor { .. }
            | Self::DcVoltageSource { .. }
            | Self::Capacitor { .. }
            | Self::Inductor { .. }
            | Self::Diode { .. } => true,
        }
    }

    /// Local values follow evaluate() order: terminal potentials, port currents, then internal
    /// states. Each scale uses the unit of its unknown.
    pub fn unknown_units(&self) -> Vec<super::UnknownUnit> {
        use super::UnknownUnit::{Ampere, Volt};
        let mut units = vec![Ampere; self.unknown_count()];
        units[0] = Volt;
        units[1] = Volt;
        for port in 2..self.port_count() {
            units[2 * port - 1] = Volt;
        }
        if let Some(state) = self.internal_state() {
            units[state.row] = state.unit;
        }
        units
    }

    pub(crate) fn detector_row(&self) -> Option<usize> {
        matches!(self, Self::Regulator(_)).then_some(super::regulator::DETECTOR_ROW)
    }

    pub(crate) fn internal_state(&self) -> Option<InternalState> {
        if let Some((_, row)) = self.thermal_node() {
            Some(InternalState {
                row,
                unit: super::UnknownUnit::Kelvin,
                reconstruct_always: matches!(self, Self::ThermalResistor(_)),
            })
        } else {
            self.detector_row().map(|row| InternalState {
                row,
                unit: super::UnknownUnit::VoltSquared,
                reconstruct_always: false,
            })
        }
    }

    pub(crate) fn negative_internal_state(&self, values: &[f64]) -> Option<InternalState> {
        self.internal_state()
            .filter(|state| values[state.row] < 0.0)
    }

    /// Dimensionless margin. In the game a junction may carry up to 100 times
    /// continuous power (one thermal budget in 10 ms). Dielectric clamps arc
    /// above withstand and fail immediately at twice withstand. Below these
    /// limits the normal heat balance determines the lifetime.
    pub(crate) fn surge_margin(&self, volts: f64, amperes: f64) -> Option<f64> {
        match self {
            Self::Rectifier(m) if m.damage => Some(volts * amperes / m.watts / 100.0 - 1.0),
            Self::Insulation(m) if m.damage => Some(volts.abs() / m.withstand_volts / 2.0 - 1.0),
            _ => None,
        }
    }

    pub fn thermal_node(&self) -> Option<(super::thermal::ThermalResistor, usize)> {
        match *self {
            Self::Insulation(model) => Some((model.thermal(), 3)),
            Self::Rectifier(model) => Some((model.thermal(), 3)),
            Self::Arc(model) => Some((model.thermal(), 3)),
            Self::ThermalResistor(model) => Some((model, 3)),
            Self::TappedWire(model) => Some((model.thermal, 2 * model.ports - 1)),
            _ => None,
        }
    }
    pub(crate) fn relay_margin(&self, coil_voltage: f64) -> Option<f64> {
        let Self::Relay {
            pickup_volts,
            dropout_volts,
            active,
            ..
        } = *self
        else {
            return None;
        };
        Some(if active {
            dropout_volts - coil_voltage.abs()
        } else {
            coil_voltage.abs() - pickup_volts
        })
    }

    pub fn relay_transition(&self, coil_voltage: f64) -> Option<bool> {
        let Self::Relay { active, .. } = *self else {
            return None;
        };
        (self.relay_margin(coil_voltage)? >= 0.).then_some(!active)
    }
    pub fn source_clock(&self) -> Option<(f64, f64)> {
        match *self {
            Self::FieldAcShaft {
                omega, pole_pairs, ..
            } => Some((omega * pole_pairs / std::f64::consts::TAU, 0.0)),
            Self::Broadcast(ref station) => station.frequency().map(|hz| (hz, 0.0)),
            Self::RadioTransmitter { hertz, phase, .. } => Some((hertz, phase)),
            Self::Mixer { hertz, phase, .. } => Some((hertz, phase)),
            Self::SineVoltageSource { hertz, phase, .. } => Some((hertz, phase)),
            Self::AcShaft {
                omega, pole_pairs, ..
            } => Some((omega * pole_pairs / std::f64::consts::TAU, 0.0)),
            _ => None,
        }
    }
    /// Signed shaft torque in N m. At stall the electrical power vanishes,
    /// but a winding carrying current can still exert torque.
    pub(crate) fn shaft_torque(&self, clock_radians: f64, amps: f64, field_amps: f64) -> f64 {
        match *self {
            Self::ShaftBoundary {
                newton_metres_per_ampere,
                ..
            } => newton_metres_per_ampere * amps,
            Self::AcShaft { k, phase, .. } => {
                k * super::catalog::sin_cos(clock_radians + phase).0 * amps
            }
            Self::FieldShaft { k, .. } => k * field_amps * amps,
            Self::FieldAcShaft { k, phase, .. } => {
                k * super::catalog::sin_cos(clock_radians + phase).0 * field_amps * amps
            }
            _ => 0.0,
        }
    }

    pub fn source_voltage(&self, clock: f64) -> Option<f64> {
        match *self {
            Self::SineVoltageSource { offset, peak, .. } => {
                Some(offset + peak * super::catalog::sin_cos(clock).0)
            }
            Self::AcShaft {
                k, omega, phase, ..
            } => Some(k * omega * super::catalog::sin_cos(clock + phase).0),
            _ => None,
        }
    }
    pub fn impulse_current(&self, time: f64) -> Option<f64> {
        if let Self::Impulse {
            start,
            peak,
            rise,
            fall,
            continuing,
            duration,
            ..
        } = *self
        {
            let t = time - start;
            if t < 0.0 || t > duration {
                return Some(0.0);
            }
            let normalization = super::catalog::coefficients!(
                [rise, fall],
                {
                    let maximum = rise * fall / (fall - rise) * (fall / rise).ln();
                    (-maximum / fall).exp() - (-maximum / rise).exp()
                },
                2,
                f64
            );
            Some(
                peak * ((-t / fall).exp() - (-t / rise).exp()) / normalization
                    + continuing
                        * super::catalog::sin_cos(std::f64::consts::PI * t / duration)
                            .0
                            .powi(2),
            )
        } else {
            None
        }
    }
    pub fn port_count(&self) -> usize {
        if matches!(self, Self::ControlledGain { .. }) {
            return 6;
        }
        if matches!(
            self,
            Self::IdealTransformer { .. } | Self::AntennaPair { .. }
        ) {
            return 4;
        }
        if matches!(self, Self::FieldAcShaft { .. }) {
            return 4;
        }
        if let Self::TappedWire(model) = *self {
            return model.ports;
        }
        if matches!(
            self,
            Self::Windings(_)
                | Self::Converter { .. }
                | Self::Relay { .. }
                | Self::Mixer { .. }
                | Self::RadioTransmitter { .. }
                | Self::FieldShaft { .. }
        ) {
            return 4;
        }
        if matches!(
            self,
            Self::Bipolar(_)
                | Self::Mosfet(_)
                | Self::Meter { .. }
                | Self::BatteryContact { .. }
                | Self::Regulator(_)
        ) {
            3
        } else {
            2
        }
    }
    pub fn electrical_edges(&self) -> Vec<(usize, usize)> {
        if let Self::Relay {
            active,
            inverted,
            open_ohms: 0.0,
            ..
        } = *self
            && active == inverted
        {
            return vec![(0, 1)];
        }
        if matches!(self, Self::ControlledGain { .. }) {
            return vec![(0, 1), (2, 3), (4, 5)];
        }
        if matches!(
            self,
            Self::IdealTransformer { .. } | Self::AntennaPair { .. }
        ) {
            return vec![(0, 1), (2, 3)];
        }
        if matches!(self, Self::FieldAcShaft { .. }) {
            return vec![(0, 1), (2, 3)];
        }
        if matches!(self, Self::BatteryContact { .. }) {
            vec![(0, 1)]
        } else if matches!(self, Self::Meter { .. }) {
            vec![(0, 2)]
        } else if matches!(
            self,
            Self::Windings(_)
                | Self::Converter { .. }
                | Self::Relay { .. }
                | Self::Mixer { .. }
                | Self::RadioTransmitter { .. }
                | Self::FieldShaft { .. }
        ) {
            vec![(0, 1), (2, 3)]
        } else {
            (1..self.port_count()).map(|j| (0, j)).collect()
        }
    }
    pub fn is_dynamic(&self) -> bool {
        matches!(self, Self::Regulator(_))
            || self.thermal_node().is_some()
            || self.capacitance().is_some()
            || matches!(
                self,
                Self::Inductor { .. }
                    | Self::Bipolar(_)
                    | Self::Mosfet(_)
                    | Self::Windings(_)
                    | Self::ThermalResistor(_)
            )
    }
    pub fn control_capacitances(&self) -> Option<(f64, f64)> {
        match self {
            Self::Bipolar(m) => Some((m.base_emitter_farads, m.base_collector_farads)),
            Self::Mosfet(m) => Some((m.gate_source_farads, m.gate_drain_farads)),
            _ => None,
        }
    }
    pub fn same_kind(&self, other: &Self) -> bool {
        if matches!((self, other), (Self::Windings(_), Self::Windings(_))) {
            return true;
        }
        if self.thermal_node().is_some() && other.thermal_node().is_some() {
            return true;
        }
        matches!(
            (self, other),
            (Self::ThermalResistor(_), Self::ThermalResistor(_))
        ) || self.parameters().0 == other.parameters().0
    }
    pub fn validate(&self) -> Result<(), Diagnostic> {
        match *self {
            Self::FieldShaft { k, omega }
                if k.is_finite() && k.abs() <= 1e6 && omega.is_finite() && omega.abs() <= 1e6 =>
            {
                Ok(())
            }
            Self::FieldAcShaft {
                k,
                omega,
                pole_pairs,
                phase,
            } => Self::AcShaft {
                k,
                omega,
                pole_pairs,
                phase,
            }
            .validate(),
            Self::ControlledGain {
                full_scale,
                bias,
                span,
            } if full_scale.is_finite()
                && full_scale > 0.0
                && bias.is_finite()
                && span.is_finite() =>
            {
                Ok(())
            }
            Self::IdealTransformer { gain } if gain.is_finite() && gain >= 0.0 => Ok(()),
            Self::AntennaPair { siemens, coupling }
                if siemens.is_finite() && siemens > 0.0 && coupling.abs() < 1.0 =>
            {
                Ok(())
            }
            Self::Broadcast(ref station) => station.validate(),
            Self::RadioTransmitter {
                hertz,
                phase,
                ref audio,
            } => {
                audio.validate()?;
                Self::Mixer {
                    hertz,
                    phase,
                    ratio: 1.0,
                }
                .validate()
            }
            Self::Mixer {
                hertz,
                phase,
                ratio,
            } if [hertz, phase, ratio].iter().all(|v| v.is_finite())
                && (0.0..=20000.0).contains(&hertz)
                && ratio > 0.0
                && ratio <= 100.0 =>
            {
                Ok(())
            }
            Self::Audio(ref model) => model.validate(),
            Self::Impulse {
                start,
                peak,
                rise,
                fall,
                ohms,
                continuing,
                duration,
            } if [start, peak, rise, fall, ohms, continuing, duration]
                .iter()
                .all(|v| v.is_finite())
                && start >= 0.0
                && peak >= 0.0
                && continuing >= 0.0
                && rise > 0.0
                && fall > rise
                && ohms > 0.0
                && duration >= fall =>
            {
                Ok(())
            }
            Self::Regulator(model) => model.validate(),
            Self::Arc(model) => model.validate(),
            Self::TappedWire(model) => model.validate(),
            Self::Relay {
                coil_ohms,
                closed_ohms,
                open_ohms,
                pickup_volts,
                dropout_volts,
                ..
            } if [
                coil_ohms,
                closed_ohms,
                open_ohms,
                pickup_volts,
                dropout_volts,
            ]
            .iter()
            .all(|v| v.is_finite())
                && coil_ohms > 0.0
                && closed_ohms > 0.0
                && (open_ohms == 0.0 || open_ohms > closed_ohms)
                && dropout_volts >= 0.0
                && pickup_volts > dropout_volts =>
            {
                Ok(())
            }
            Self::AcShaft {
                k,
                omega,
                pole_pairs,
                phase,
            } if [k, omega, pole_pairs, phase].iter().all(|x| x.is_finite())
                && k >= 0.0
                && k <= 1e6
                && omega.abs() <= 1e6
                && (1.0..=128.0).contains(&pole_pairs)
                && pole_pairs.fract() == 0.0 =>
            {
                Ok(())
            }
            Self::Converter {
                output_volts,
                knee_volts,
                efficiency,
            } if output_volts.is_finite()
                && output_volts >= 0.0
                && knee_volts.is_finite()
                && knee_volts > 0.0
                && efficiency.is_finite()
                && efficiency > 0.0
                && efficiency <= 1.0 =>
            {
                Ok(())
            }
            Self::BatteryContact {
                ohms,
                full_volts,
                taper_volts,
            } if [ohms, full_volts, taper_volts]
                .iter()
                .all(|x| x.is_finite() && *x > 0.0)
                && taper_volts <= full_volts =>
            {
                Ok(())
            }
            Self::ShaftBoundary {
                newton_metres_per_ampere: k,
                radians_per_second: omega,
            } if k.is_finite()
                && (0.0..=1e6).contains(&k)
                && omega.is_finite()
                && omega.abs() <= 1e6 =>
            {
                Ok(())
            }
            Self::Insulation(model) => model.validate(),
            Self::Rectifier(model) => model.validate(),
            Self::ThermalResistor(model) => model.validate(),
            Self::Windings(model) => model.validate(),
            Self::Bipolar(model) => model.validate(),
            Self::Mosfet(model) => model.validate(),
            Self::Resistor { ohms } | Self::Meter { ohms } if ohms.is_finite() && ohms > 0.0 => {
                Ok(())
            }
            Self::DcVoltageSource { volts } if volts.is_finite() => Ok(()),
            Self::Capacitor { farads } if farads.is_finite() && farads > 0.0 => Ok(()),
            Self::Inductor { henries } if henries.is_finite() && henries > 0.0 => Ok(()),
            Self::Diode {
                saturation_amperes,
                thermal_volts,
                junction_farads,
            } if saturation_amperes.is_finite()
                && saturation_amperes > 0.0
                && thermal_volts.is_finite()
                && thermal_volts > 0.0
                && junction_farads.is_finite()
                && junction_farads >= 0.0 =>
            {
                Ok(())
            }
            Self::SineVoltageSource {
                offset,
                peak,
                hertz,
                phase,
            } if [offset, peak, hertz, phase].iter().all(|v| v.is_finite())
                && peak >= 0.0
                && hertz >= 0.0 =>
            {
                Ok(())
            }
            _ => Err(rejected(
                "Invalid constitutive parameters: expected finite values within model ranges",
            )),
        }
    }

    pub fn is_nonlinear(&self) -> bool {
        if matches!(
            self,
            Self::ControlledGain { .. }
                | Self::Rectifier(_)
                | Self::Insulation(_)
                | Self::TappedWire(_)
                | Self::Arc(_)
                | Self::Regulator(_)
        ) {
            return true;
        }
        matches!(
            self,
            Self::Diode { .. }
                | Self::Bipolar(_)
                | Self::Mosfet(_)
                | Self::ThermalResistor(_)
                | Self::BatteryContact { .. }
                | Self::Converter { .. }
        )
    }

    /// With fixed resistance, current determines heating and temperature has no feedback into the
    /// electrical equations.
    pub(crate) fn fixed_resistance_thermal_row(&self) -> Option<usize> {
        match self {
            Self::ThermalResistor(model) if model.coefficient_per_kelvin == 0.0 => Some(3),
            Self::TappedWire(model) if model.thermal.coefficient_per_kelvin == 0.0 => {
                Some(2 * model.ports - 1)
            }
            _ => None,
        }
    }

    pub fn constraint_is_current(&self) -> bool {
        matches!(
            self,
            Self::Capacitor { .. }
                | Self::Diode { .. }
                | Self::Rectifier(_)
                | Self::Insulation(_)
                | Self::Arc(_)
                | Self::Impulse { .. }
        )
    }

    pub fn capacitance(&self) -> Option<f64> {
        match *self {
            Self::Capacitor { farads } => Some(farads),
            Self::Diode {
                junction_farads, ..
            } if junction_farads > 0.0 => Some(junction_farads),
            _ => None,
        }
    }
}

impl DeviceModel for Element {
    fn unknown_count(&self) -> usize {
        2 * self.port_count() - 1
            + usize::from(self.thermal_node().is_some() || matches!(self, Self::Regulator(_)))
    }

    fn evaluate(&self, values: &[f64], time_seconds: f64) -> Result<Evaluation, Diagnostic> {
        self.validate()?;
        if values.len() != self.unknown_count()
            || values.iter().any(|v| !v.is_finite())
            || !time_seconds.is_finite()
            || time_seconds < 0.0
        {
            return Err(rejected("Invalid local values or physical time"));
        }
        if let Self::ControlledGain {
            full_scale,
            bias,
            span,
        } = *self
        {
            return Ok(
                super::radio_ports::controlled_gain(values, full_scale, bias, span).finish(),
            );
        }
        if let Self::AntennaPair { siemens, coupling } = *self {
            return Ok(super::radio_ports::antenna_pair(values, siemens, coupling).finish());
        }
        if let Self::Insulation(model) = self {
            return model.evaluate(values);
        }
        if let Self::Rectifier(model) = self {
            return model.evaluate(values);
        }
        if let Self::ThermalResistor(model) = self {
            return model.evaluate(values);
        }
        if let Self::TappedWire(model) = self {
            return model.evaluate(values);
        }
        if let Self::Arc(model) = self {
            return model.evaluate(values);
        }
        if let Self::Regulator(model) = self {
            return model.evaluate(values);
        }
        if let Self::Audio(model) = self {
            return model.evaluate(values, time_seconds);
        }
        if let Self::FieldAcShaft {
            k,
            omega,
            pole_pairs,
            phase,
        } = *self
        {
            return Self::FieldShaft {
                k: k * super::catalog::sin_cos(omega * pole_pairs * time_seconds + phase).0,
                omega,
            }
            .evaluate(values, time_seconds);
        }
        if let Self::FieldShaft { k, omega } = *self {
            let mut jac = super::catalog::four_terminal_jacobian();
            jac[14] = 1.0;
            jac[15] = -1.0;
            jac[18] = -k * omega;
            jac[31] = 1.0;
            jac[33] = -1.0;
            let mut units = vec![ResidualUnit::Ampere; 7];
            units[2] = ResidualUnit::Volt;
            units[4] = ResidualUnit::Volt;
            return Ok(Evaluation {
                residual_units: units,
                residual: vec![
                    values[2],
                    -values[2] - values[4] - values[6],
                    values[0] - values[1] - k * omega * values[4],
                    values[4],
                    values[3] - values[5],
                    values[6],
                    values[4] + values[6],
                ],
                residual_jacobian: jac,
                charge: vec![0.0; 7],
                charge_jacobian: super::zero_jacobian(49),
                stored_joules: 0.0,
                dissipated_watts: 0.0,
            });
        }
        if let Self::RadioTransmitter {
            hertz,
            phase,
            ref audio,
        } = *self
        {
            return Self::Mixer {
                hertz,
                phase,
                ratio: 0.5 * (1.0 + audio.voltage(time_seconds).clamp(-1.0, 1.0)),
            }
            .evaluate(values, time_seconds);
        }
        let turns_gain = match *self {
            Self::IdealTransformer { gain } => Some(gain),
            Self::Mixer {
                hertz,
                phase,
                ratio,
            } => Some(
                ratio
                    * super::catalog::sin_cos(std::f64::consts::TAU * hertz * time_seconds + phase)
                        .1,
            ),
            _ => None,
        };
        if let Some(gain) = turns_gain {
            return Ok(super::radio_ports::turns(values, gain).finish());
        }
        if let Self::Windings(model) = self {
            return model.evaluate(values);
        }
        if let Self::Bipolar(model) = self {
            return model.evaluate(values);
        }
        if let Self::Mosfet(model) = self {
            return model.evaluate(values);
        }
        if let Self::Relay {
            coil_ohms,
            closed_ohms,
            open_ohms,
            inverted,
            active,
            ..
        } = *self
        {
            let resistance = if active ^ inverted {
                closed_ohms
            } else {
                open_ohms
            };
            let mut jac = super::catalog::four_terminal_jacobian();
            jac[14] = 1.0;
            jac[15] = -1.0;
            jac[16] = -coil_ohms;
            let mut units = vec![ResidualUnit::Ampere; 7];
            units[2] = ResidualUnit::Volt;
            let contact = if resistance == 0.0 {
                // The open contact constrains current only. Each disconnected
                // island gets its own voltage reference in electrical_edges.
                jac[32] = 1.0;
                values[4]
            } else {
                jac[31] = 1.0;
                jac[32] = -resistance;
                jac[33] = -1.0;
                units[4] = ResidualUnit::Volt;
                values[3] - values[5] - resistance * values[4]
            };
            return Ok(Evaluation {
                residual_units: units,
                residual: vec![
                    values[2],
                    -values[2] - values[4] - values[6],
                    values[0] - values[1] - coil_ohms * values[2],
                    values[4],
                    contact,
                    values[6],
                    values[4] + values[6],
                ],
                residual_jacobian: jac,
                charge: vec![0.0; 7],
                charge_jacobian: super::zero_jacobian(49),
                stored_joules: 0.0,
                dissipated_watts: coil_ohms * values[2] * values[2]
                    + resistance * values[4] * values[4],
            });
        }
        if let Self::Converter {
            output_volts,
            knee_volts,
            efficiency,
        } = *self
        {
            let input = values[3] - values[5];
            let output = values[0] - values[1];
            let current = values[2];
            let (low_gain, inverse_efficiency) = super::catalog::coefficients!(
                [output_volts, knee_volts, efficiency],
                (output_volts / knee_volts, 1.0 / efficiency),
                3,
                (f64, f64)
            );
            let ratio = if input > knee_volts {
                output_volts / input
            } else {
                low_gain
            };
            let derivative = if input > knee_volts {
                -ratio / input
            } else {
                0.0
            };
            let factor = if input * current < 0.0 {
                inverse_efficiency
            } else {
                efficiency
            };
            let mut jac = super::catalog::four_terminal_jacobian();
            jac[14] = 1.0;
            jac[15] = -1.0;
            jac[17] = -ratio - input * derivative;
            jac[19] = ratio + input * derivative;
            jac[30] = factor * ratio;
            jac[31] = factor * derivative * current;
            jac[32] = 1.0;
            jac[33] = -factor * derivative * current;
            let loss = (factor - 1.0) * (-ratio * input * current);
            let mut units = vec![ResidualUnit::Ampere; 7];
            units[2] = ResidualUnit::Volt;
            return Ok(Evaluation {
                residual_units: units,
                residual: vec![
                    current,
                    -current - values[4] - values[6],
                    output - ratio * input,
                    values[4],
                    values[4] + factor * ratio * current,
                    values[6],
                    values[4] + values[6],
                ],
                residual_jacobian: jac,
                charge: vec![0.0; 7],
                charge_jacobian: super::zero_jacobian(49),
                stored_joules: 0.0,
                dissipated_watts: loss,
            });
        }
        if matches!(self, Self::BatteryContact { .. }) {
            let transport = self.transport(values)?;
            return Ok(Evaluation {
                residual_units: vec![ResidualUnit::Ampere; 5],
                residual: vec![
                    values[2],
                    -values[2] - values[4],
                    values[2] - transport.main_amps,
                    values[4],
                    values[4],
                ],
                charge: vec![0.0; 5],
                charge_jacobian: super::zero_jacobian(25),
                residual_jacobian: transport.jacobian(),
                stored_joules: 0.0,
                dissipated_watts: transport.loss(values[0] - values[1], values[3] - values[1]),
            });
        }
        if let Self::Meter { ohms } = *self {
            let current = values[2];
            let mut jac = super::zero_jacobian(25);
            jac[2] = 1.0;
            jac[7] = -1.0;
            jac[9] = -1.0;
            jac[10] = 1.0;
            jac[12] = -ohms;
            jac[13] = -1.0;
            jac[19] = 1.0;
            jac[22] = 1.0;
            jac[24] = 1.0;
            return Ok(Evaluation {
                residual: meter_residual(ohms, values).to_vec(),
                charge: vec![0.0; 5],
                residual_jacobian: jac,
                charge_jacobian: super::zero_jacobian(25),
                residual_units: vec![
                    ResidualUnit::Ampere,
                    ResidualUnit::Ampere,
                    ResidualUnit::Volt,
                    ResidualUnit::Ampere,
                    ResidualUnit::Ampere,
                ],
                stored_joules: 0.0,
                dissipated_watts: ohms * current * current,
            });
        }
        let [va, vb, current] = [values[0], values[1], values[2]];
        let voltage = va - vb;
        let (mut residual, mut charge, mut residual_units) = super::local_rows();
        charge.resize(3, 0.0);
        charge.fill(0.0);
        let mut charge_jacobian = super::zero_jacobian(9);
        let (constraint, derivatives, stored_joules, dissipated_watts) = match *self {
            Self::Impulse { ohms, .. } => (
                current - voltage / ohms + self.impulse_current(time_seconds).unwrap(),
                [-1.0 / ohms, 1.0 / ohms, 1.0],
                0.0,
                voltage * voltage / ohms,
            ),
            Self::AcShaft {
                k,
                omega,
                pole_pairs,
                phase,
            } => {
                let angle =
                    (omega * pole_pairs * time_seconds).rem_euclid(std::f64::consts::TAU) + phase;
                (
                    voltage - k * omega * super::catalog::sin_cos(angle).0,
                    [1.0, -1.0, 0.0],
                    0.0,
                    0.0,
                )
            }
            Self::Bipolar(_)
            | Self::Mosfet(_)
            | Self::Windings(_)
            | Self::Rectifier(_)
            | Self::Insulation(_)
            | Self::ThermalResistor(_)
            | Self::BatteryContact { .. }
            | Self::Converter { .. }
            | Self::Relay { .. }
            | Self::TappedWire(_)
            | Self::Arc(_)
            | Self::Regulator(_)
            | Self::Audio(_)
            | Self::Mixer { .. }
            | Self::RadioTransmitter { .. }
            | Self::FieldShaft { .. }
            | Self::FieldAcShaft { .. }
            | Self::ControlledGain { .. }
            | Self::IdealTransformer { .. }
            | Self::AntennaPair { .. }
            | Self::Meter { .. } => {
                unreachable!("multiport evaluation handled above")
            }
            Self::Broadcast(ref station) => {
                let ohms = station.resistance();
                (
                    voltage - ohms * current,
                    [1.0, -1.0, -ohms],
                    0.0,
                    ohms * current * current,
                )
            }
            Self::ShaftBoundary {
                newton_metres_per_ampere: k,
                radians_per_second: omega,
            } => {
                if !(k * current).is_finite() {
                    return Err(rejected("Non-finite shaft torque"));
                }
                (voltage - k * omega, [1.0, -1.0, 0.0], 0.0, 0.0)
            }
            Self::DcVoltageSource { volts } => (voltage - volts, [1.0, -1.0, 0.0], 0.0, 0.0),
            Self::SineVoltageSource {
                offset,
                peak,
                hertz,
                phase,
            } => {
                let cycles = hertz * time_seconds;
                if !cycles.is_finite() {
                    return Err(rejected("Non-finite source phase"));
                }
                let angle = std::f64::consts::TAU * cycles.fract()
                    + phase.rem_euclid(std::f64::consts::TAU);
                (
                    voltage - offset - peak * super::catalog::sin_cos(angle).0,
                    [1.0, -1.0, 0.0],
                    0.0,
                    0.0,
                )
            }
            Self::Diode { .. }
            | Self::Resistor { .. }
            | Self::Capacitor { .. }
            | Self::Inductor { .. } => {
                let stamp = self
                    .passive_stamp(voltage, current)
                    .expect("scalar passive element")?;
                charge[2] = stamp.charge;
                charge_jacobian[6..9].copy_from_slice(&stamp.charge_derivatives);
                (
                    stamp.constraint,
                    stamp.derivatives,
                    stamp.stored_joules,
                    stamp.dissipated_watts,
                )
            }
        };
        residual.clear();
        residual.extend([current, -current, constraint]);
        residual_units.clear();
        residual_units.extend([
            ResidualUnit::Ampere,
            ResidualUnit::Ampere,
            if self.constraint_is_current() {
                ResidualUnit::Ampere
            } else {
                ResidualUnit::Volt
            },
        ]);
        if residual.iter().chain(&charge).any(|v| !v.is_finite())
            || !dissipated_watts.is_finite()
            || !stored_joules.is_finite()
        {
            return Err(rejected("Non-finite constitutive evaluation"));
        }
        Ok(Evaluation {
            residual_units,
            charge,
            residual,
            charge_jacobian,
            residual_jacobian: super::jacobian_values(&[
                0.0,
                0.0,
                1.0,
                0.0,
                0.0,
                -1.0,
                derivatives[0],
                derivatives[1],
                derivatives[2],
            ]),
            stored_joules,
            dissipated_watts,
        })
    }
}
