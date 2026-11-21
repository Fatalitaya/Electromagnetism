//! Block coordinates are sent after resistance (antenna) or tuning frequency (radio).
use super::{
    audio::Audio,
    element::{Element, rejected},
};
use em_protocol::contract::Diagnostic;

#[derive(Clone, Debug, PartialEq)]
pub enum Role {
    Antenna { ohms: f64 },
    Receiver { hertz: f64 },
    Transmitter { hertz: f64, audio: Audio },
}
#[derive(Clone, Debug, PartialEq)]
pub struct Station {
    pub position: [f64; 3],
    pub role: Role,
}
impl Station {
    pub fn decode(tag: u32, p: &[f64]) -> Result<Self, Diagnostic> {
        let [value, x, y, z, tail @ ..] = p else {
            return Err(rejected("Missing broadcast coordinates"));
        };
        let role = match tag {
            31 if tail.is_empty() => Role::Antenna { ohms: *value },
            32 if tail.is_empty() => Role::Receiver { hertz: *value },
            33 => {
                let Element::Audio(audio) = Element::from_parameters(24, tail)? else {
                    unreachable!()
                };
                Role::Transmitter {
                    hertz: *value,
                    audio,
                }
            }
            _ => return Err(rejected("Invalid broadcast parameters")),
        };
        Ok(Self {
            position: [*x, *y, *z],
            role,
        })
    }
    pub fn parameters(&self) -> (u32, Vec<f64>) {
        let (tag, value) = match self.role {
            Role::Antenna { ohms } => (31, ohms),
            Role::Receiver { hertz } => (32, hertz),
            Role::Transmitter { hertz, .. } => (33, hertz),
        };
        let mut p = vec![value];
        p.extend(self.position);
        if let Role::Transmitter { ref audio, .. } = self.role {
            p.extend(audio.parameters());
        }
        (tag, p)
    }
    pub fn validate(&self) -> Result<(), Diagnostic> {
        if self
            .position
            .iter()
            .any(|v| v.fract() != 0.0 || v.abs() > i32::MAX as f64)
            || self
                .frequency()
                .is_some_and(|f| !(100.0..=20000.0).contains(&f))
        {
            return Err(rejected("Invalid broadcast position or tuning"));
        }
        match &self.role {
            Role::Antenna { ohms } if !ohms.is_finite() || *ohms <= 0.0 => {
                Err(rejected("Invalid antenna resistance"))
            }
            Role::Transmitter { audio, .. } => audio.validate(),
            _ => Ok(()),
        }
    }
    pub fn frequency(&self) -> Option<f64> {
        match self.role {
            Role::Antenna { .. } => None,
            Role::Transmitter { hertz, .. } | Role::Receiver { hertz } => Some(hertz),
        }
    }
    pub fn resistance(&self) -> f64 {
        match self.role {
            Role::Antenna { ohms } => ohms,
            Role::Receiver { .. } => 0.0,
            Role::Transmitter { ref audio, .. } => audio.ohms,
        }
    }
}
