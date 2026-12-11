//! Scramble Tools' entity models that take calls, as the computers they
//! run on do: avb-endpointd's, and the one this crate runs on a Mac.

use atdecc::EntityModelId;

/// The model of the entity this crate runs on a Mac, its revision left
/// out.
const MAC_MODEL: u64 = 0x8c1f_6436_c020_0000;

/// Whether an entity's model is one that may take calls, under Scramble
/// Tools' MA-S: one of avb-endpointd's, whose entities take them for the
/// apps on their computers, or the Mac's this crate runs, from revision 6.
pub fn may_take_calls(model: EntityModelId) -> bool {
    let daemon = model.0 & 0xffff_ffff_ff01_0000 == 0x8c1f_6436_c001_0000;
    let mac = model.0 & !0xff == MAC_MODEL && model.0 & 0xff >= 6;
    daemon || mac
}

/// Whether an entity of `model` sends video only in a call: the Mac's
/// this crate runs, which has no camera to send otherwise.
pub fn video_in_calls_only(model: EntityModelId) -> bool {
    model.0 & !0xff == MAC_MODEL
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_avb_endpointd_models_are_asked() {
        assert!(may_take_calls(EntityModelId(0x8c1f_6436_c001_2345)));
        // An ESP board's, and a Milan device's.
        assert!(!may_take_calls(EntityModelId(0x8c1f_6436_c030_0001)));
        assert!(!may_take_calls(EntityModelId(0x001b_c50a_c100_0001)));
    }
}
