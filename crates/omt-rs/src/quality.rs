//! The quality tiers OMT names, one for both directions.

use crate::vmx::VmxProfile;

/// A VMX bitrate tier. It never changes the picture size.
///
/// A sender encodes at a tier ([`profile`](Self::profile), in
/// [`SenderConfig`](crate::SenderConfig)); a receiver asks a sender for one
/// ([`ReceiverOptions`](crate::ReceiverOptions), OMT's "Suggested Quality").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Quality {
    Low,
    /// The tier a sender uses unless it is told otherwise.
    Medium,
    High,
}

impl Quality {
    /// The VMX profile that encodes this tier.
    pub fn profile(self) -> VmxProfile {
        match self {
            Self::Low => VmxProfile::OmtLq,
            Self::Medium => VmxProfile::OmtSq,
            Self::High => VmxProfile::OmtHq,
        }
    }

    /// The tier's name in a receiver's `OMTSettings` request.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_tier_has_its_own_profile_and_medium_is_the_default() {
        assert_eq!(Quality::Low.profile(), VmxProfile::OmtLq);
        assert_eq!(Quality::High.profile(), VmxProfile::OmtHq);
        let config = crate::SenderConfig::new("n", 0, 0, (30, 1));
        assert_eq!(Quality::Medium.profile(), config.profile);
    }
}
