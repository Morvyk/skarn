// SKARN PATCH: tearing page flips, asked for by the compositor frame by frame. What is kept
// here is the wish, what became of the last frame, and whether the driver keeps refusing;
// and the rule for which frames may tear at all.

/// How many tearing flips in a row the driver may refuse before none is tried any more. One
/// refusal can be the frame's own (a buffer the driver will not flip to without a vertical
/// blank, such as the first one of a client that is scanned out directly); several are the
/// driver's: it has no tearing flips.
const GIVE_UP: u8 = 3;

#[derive(Debug, Default)]
pub(super) struct Tearing {
    /// Asked for, for the frames to come.
    wanted: bool,
    /// Flips refused in a row since the last one that tore.
    refusals: u8,
    /// Whether the frame submitted last tore.
    tore: bool,
}

impl Tearing {
    /// The compositor asks for tearing, or no longer. Asking anew forgets the refusals.
    pub(super) fn ask(&mut self, wanted: bool) {
        if wanted && !self.wanted {
            self.refusals = 0;
        }
        self.wanted = wanted;
    }

    /// Whether a frame that can tear is to be tried as a tearing flip.
    pub(super) fn may_try(&self) -> bool {
        self.wanted && !self.gave_up()
    }

    /// Whether the driver refused so often that nothing is tried until asked anew.
    pub(super) fn gave_up(&self) -> bool {
        self.refusals >= GIVE_UP
    }

    /// A frame is about to be submitted: nothing is known of it yet.
    pub(super) fn begin(&mut self) {
        self.tore = false;
    }

    /// The frame was taken as a tearing flip.
    pub(super) fn torn(&mut self) {
        self.tore = true;
        self.refusals = 0;
    }

    /// The driver refused the frame as a tearing flip. Returns whether that was one too many.
    pub(super) fn refused(&mut self) -> bool {
        self.refusals = self.refusals.saturating_add(1);
        self.refusals == GIVE_UP
    }

    /// Whether the frame submitted last tore.
    pub(super) fn tore(&self) -> bool {
        self.tore
    }
}

/// One plane of a frame, as far as a tearing flip cares.
#[derive(Debug, Clone, Copy)]
pub(super) struct PlaneChange {
    /// The CRTC's primary plane.
    pub(super) primary: bool,
    /// The frame changes the plane (a new buffer, a move, switched on or off).
    pub(super) changed: bool,
    /// The plane shows a buffer, with the place, size, transform, alpha, format and modifier
    /// it had in the frame before.
    pub(super) same_properties: bool,
}

/// Whether a frame with these planes changes nothing but the primary plane's buffer: what the
/// kernel takes as an asynchronous flip. Every other plane must be as it was (since Linux 6.11
/// it may not even be named, unless its driver says otherwise), and the primary plane must get
/// a buffer, in the very place of the last one.
pub(super) fn only_flips_primary(planes: impl IntoIterator<Item = PlaneChange>) -> bool {
    let mut flips = false;
    for plane in planes {
        if plane.primary {
            if !(plane.changed && plane.same_properties) {
                return false;
            }
            flips = true;
        } else if plane.changed {
            return false;
        }
    }
    flips
}

#[cfg(test)]
mod tests {
    use super::*;

    fn primary(changed: bool, same_properties: bool) -> PlaneChange {
        PlaneChange {
            primary: true,
            changed,
            same_properties,
        }
    }

    fn other(changed: bool) -> PlaneChange {
        PlaneChange {
            primary: false,
            changed,
            same_properties: !changed,
        }
    }

    #[test]
    fn only_a_new_buffer_on_the_primary_plane_may_tear() {
        // A new buffer in the old one's place, alone or beside planes that stay as they are.
        assert!(only_flips_primary([primary(true, true)]));
        assert!(only_flips_primary([primary(true, true), other(false), other(false)]));
        // A cursor plane that moves, an overlay that comes or goes: not this frame.
        assert!(!only_flips_primary([primary(true, true), other(true)]));
        assert!(!only_flips_primary([other(true), primary(true, true), other(false)]));
        // The primary plane itself moved, resized, changed format, or was switched on or off.
        assert!(!only_flips_primary([primary(true, false)]));
        // Nothing new on the primary plane: there is nothing to flip.
        assert!(!only_flips_primary([primary(false, true), other(false)]));
        assert!(!only_flips_primary([other(false)]));
        assert!(!only_flips_primary([]));
    }

    #[test]
    fn tearing_is_tried_while_asked_for_and_given_up_after_repeated_refusals() {
        let mut tearing = Tearing::default();
        assert!(!tearing.may_try(), "never unasked");
        tearing.ask(true);
        assert!(tearing.may_try());

        tearing.begin();
        tearing.torn();
        assert!(tearing.tore());
        // The next frame is its own: until it is submitted nothing tore.
        tearing.begin();
        assert!(!tearing.tore());

        // One refusal is the frame's; a flip that tears forgets it.
        assert!(!tearing.refused());
        assert!(tearing.may_try());
        tearing.torn();
        assert!(!tearing.refused());
        assert!(!tearing.refused());
        assert!(tearing.may_try());
        // The third in a row is the driver's: no more.
        assert!(tearing.refused());
        assert!(tearing.gave_up() && !tearing.may_try());
        assert!(!tearing.refused(), "told once");
        // Asked again while still asked for changes nothing; asked anew starts over.
        tearing.ask(true);
        assert!(!tearing.may_try());
        tearing.ask(false);
        assert!(!tearing.may_try());
        tearing.ask(true);
        assert!(tearing.may_try() && !tearing.gave_up());
    }
}
