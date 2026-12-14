//! The kinds of browser a profile is drawn among: an engine family's
//! population, narrowed by the `stealth.identity.*` settings.

use std::collections::BTreeSet;
use std::fmt;

use crate::candidates::{Candidate, all};
use crate::population::{Architecture, Brand, Device, EngineFamily, Kind, Os};

/// An engine family's population narrowed to some operating systems,
/// devices, brands, and CPU ISA, each a value the population holds and none
/// leaving it empty. Only [`Constraints::narrowed`] and
/// [`Constraints::narrowed_with_architecture`] make one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Constraints {
    family: EngineFamily,
    os: Vec<Os>,
    device: Vec<Device>,
    brand: Vec<Brand>,
    architecture: Architecture,
    warnings: Vec<NarrowingWarning>,
}

/// A non-fatal warning recorded while narrowing a population.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum NarrowingWarning {
    /// The caller explicitly requested a CPU ISA that differs from the
    /// compile-time host ISA, which can contradict host NaN sign-bit and
    /// WASM Relaxed SIMD behavior.
    CrossIsa {
        requested: Architecture,
        host: Architecture,
    },
}

impl fmt::Display for NarrowingWarning {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CrossIsa { requested, host } => write!(
                formatter,
                "requested Chromium architecture `{requested}` differs from compile-time host ISA `{host}`; NaN sign-bit and WASM Relaxed SIMD behavior may contradict Sec-CH-UA-Arch"
            ),
        }
    }
}

/// A `stealth.identity.*` setting's key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NarrowingKey {
    Os,
    Device,
    Brand,
}

impl fmt::Display for NarrowingKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Os => "os",
            Self::Device => "device",
            Self::Brand => "brand",
        })
    }
}

/// Why a narrowing draws from nothing.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum NarrowingError {
    #[error(
        "`{value}` is no {key} of the {family} population, which holds {}",
        .population.join(", ")
    )]
    OutsidePopulation {
        family: EngineFamily,
        key: NarrowingKey,
        value: String,
        population: Vec<&'static str>,
    },
    #[error("no browser of the {family} population has this {key} and the identity's other values")]
    Empty {
        family: EngineFamily,
        key: NarrowingKey,
    },
}

impl NarrowingError {
    /// The setting whose values the narrowing stopped at.
    pub fn key(&self) -> NarrowingKey {
        match self {
            Self::OutsidePopulation { key, .. } | Self::Empty { key, .. } => *key,
        }
    }
}

impl Constraints {
    /// `family`'s population narrowed to the operating systems, devices
    /// and brands named, by their setting words; an empty list keeps every
    /// value. Defaults Chromium desktop `architecture` to the compile-time
    /// host CPU ISA ([`Architecture::host`]). Narrows by operating system,
    /// then device, then brand, and names the first key whose values the
    /// population does not hold or that leaves it empty.
    pub fn narrowed(
        family: EngineFamily,
        os: &[String],
        device: &[String],
        brand: &[String],
    ) -> Result<Self, NarrowingError> {
        Self::narrow_for(family, os, device, brand, Architecture::host(), false)
    }

    /// Like [`Constraints::narrowed`], but explicitly selects the target CPU
    /// ISA `architecture` for Chromium candidates. When `architecture` differs
    /// from [`Architecture::host`], records [`NarrowingWarning::CrossIsa`] in
    /// [`Constraints::warnings`].
    pub fn narrowed_with_architecture(
        family: EngineFamily,
        os: &[String],
        device: &[String],
        brand: &[String],
        architecture: Architecture,
    ) -> Result<Self, NarrowingError> {
        Self::narrow_for(family, os, device, brand, architecture, true)
    }

    /// Re-narrows these constraints for an explicit CPU ISA `architecture`,
    /// recording [`NarrowingWarning::CrossIsa`] when it differs from
    /// [`Architecture::host`].
    pub fn with_architecture(&self, architecture: Architecture) -> Result<Self, NarrowingError> {
        let os: Vec<String> = self.os.iter().map(|v| v.as_str().to_owned()).collect();
        let device: Vec<String> = self.device.iter().map(|v| v.as_str().to_owned()).collect();
        let brand: Vec<String> = self.brand.iter().map(|v| v.as_str().to_owned()).collect();
        Self::narrowed_with_architecture(self.family, &os, &device, &brand, architecture)
    }

    /// The CPU ISA these constraints target for Chromium desktop profiles.
    #[must_use]
    pub fn architecture(&self) -> Architecture {
        self.architecture
    }

    /// Any non-fatal warnings recorded when building these constraints (such as
    /// an explicit cross-ISA override).
    #[must_use]
    pub fn warnings(&self) -> &[NarrowingWarning] {
        &self.warnings
    }

    fn narrow_for(
        family: EngineFamily,
        os: &[String],
        device: &[String],
        brand: &[String],
        architecture: Architecture,
        explicit_architecture: bool,
    ) -> Result<Self, NarrowingError> {
        let whole: Vec<Kind> = all()
            .iter()
            .map(|candidate| candidate.kind)
            .filter(|kind| kind.brand.family() == family)
            .collect();
        let mut kept: Vec<Kind> = all()
            .iter()
            .filter(|candidate| {
                candidate.kind.brand.family() == family
                    && candidate.supports_architecture(architecture)
            })
            .map(|candidate| candidate.kind)
            .collect();
        let host = Architecture::host();
        let warnings = if explicit_architecture && architecture != host {
            vec![NarrowingWarning::CrossIsa {
                requested: architecture,
                host,
            }]
        } else {
            Vec::new()
        };
        Ok(Self {
            family,
            os: narrow(family, os, &whole, &mut kept, |kind| kind.os)?,
            device: narrow(family, device, &whole, &mut kept, |kind| kind.device)?,
            brand: narrow(family, brand, &whole, &mut kept, |kind| kind.brand)?,
            architecture,
            warnings,
        })
    }

    /// Whether a browser candidate may be drawn.
    pub(crate) fn admits(&self, candidate: &Candidate) -> bool {
        let kind = candidate.kind;
        kind.brand.family() == self.family
            && self.os.contains(&kind.os)
            && self.device.contains(&kind.device)
            && self.brand.contains(&kind.brand)
            && candidate.supports_architecture(self.architecture)
    }
}

/// One `stealth.identity.*` setting's values.
trait Facet: Copy + Ord {
    const KEY: NarrowingKey;
    fn word(self) -> &'static str;
}

impl Facet for Os {
    const KEY: NarrowingKey = NarrowingKey::Os;
    fn word(self) -> &'static str {
        self.as_str()
    }
}

impl Facet for Device {
    const KEY: NarrowingKey = NarrowingKey::Device;
    fn word(self) -> &'static str {
        self.as_str()
    }
}

impl Facet for Brand {
    const KEY: NarrowingKey = NarrowingKey::Brand;
    fn word(self) -> &'static str {
        self.as_str()
    }
}

/// The values of `F` named by `requested`, or all `whole` holds when it
/// names none, with `kept` narrowed to them.
fn narrow<F: Facet>(
    family: EngineFamily,
    requested: &[String],
    whole: &[Kind],
    kept: &mut Vec<Kind>,
    of: fn(Kind) -> F,
) -> Result<Vec<F>, NarrowingError> {
    let population: BTreeSet<F> = whole.iter().map(|&kind| of(kind)).collect();
    let chosen = if requested.is_empty() {
        population.into_iter().collect()
    } else {
        requested
            .iter()
            .map(|value| {
                population
                    .iter()
                    .copied()
                    .find(|facet| facet.word() == value)
                    .ok_or_else(|| NarrowingError::OutsidePopulation {
                        family,
                        key: F::KEY,
                        value: value.clone(),
                        population: population.iter().map(|facet| facet.word()).collect(),
                    })
            })
            .collect::<Result<Vec<F>, _>>()?
    };
    kept.retain(|&kind| chosen.contains(&of(kind)));
    if kept.is_empty() {
        return Err(NarrowingError::Empty {
            family,
            key: F::KEY,
        });
    }
    Ok(chosen)
}
