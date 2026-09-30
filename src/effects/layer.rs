//! The effective effects of a layer-shell surface (contract §2.6, §6.1): the `[[layer_rule]]`s'
//! result, stored in the surface's user data and recomputed when its namespace, layer or output
//! could have changed (its creation, a commit, a reload).

use std::cell::RefCell;

use smithay::{
    desktop::{layer_map_for_output, LayerSurface},
    output::Output,
};

use super::rules::{resolve_layer, Resolution, Resolved};
use crate::state::Skarn;

#[derive(Debug, Default)]
struct Stored {
    /// The hash of the facts the rules read and the generation the resolution was made under;
    /// `None` until the surface was evaluated once.
    stamp: Option<(u64, u64)>,
    resolution: Resolution,
}

/// The effective effects of one layer surface, in its user data.
#[derive(Debug, Default)]
pub struct LayerEffects {
    stored: RefCell<Stored>,
}

impl LayerEffects {
    /// The effects of `layer`, empty the first time they are asked for.
    pub fn of(layer: &LayerSurface) -> &LayerEffects {
        layer.user_data().get_or_insert(LayerEffects::default)
    }

    fn with<T>(&self, f: impl FnOnce(&mut Stored) -> T) -> T {
        f(&mut self.stored.borrow_mut())
    }

    /// Whether the surface was evaluated at least once.
    #[allow(dead_code)] // Read by the list builders (EFX.7, EFX.8) and the IPC (EFX.12).
    pub fn evaluated(&self) -> bool {
        self.with(|stored| stored.stamp.is_some())
    }

    /// What the renderer reads.
    #[allow(dead_code)] // Read by the list builders (EFX.7, EFX.8) and the IPC (EFX.12).
    pub fn resolved(&self) -> Resolved {
        self.with(|stored| stored.resolution.resolved())
    }

    /// The resolution: the effects and the indexes of the `[[layer_rule]]`s that matched.
    #[allow(dead_code)] // Read by the list builders (EFX.7, EFX.8) and the IPC (EFX.12).
    pub fn resolution(&self) -> Resolution {
        self.with(|stored| stored.resolution.clone())
    }
}

/// What the renderer reads for `layer`: [`Resolved::NONE`] until it was evaluated.
#[allow(dead_code)] // Read by the list builders (EFX.7, EFX.8).
pub fn resolved(layer: &LayerSurface) -> Resolved {
    layer
        .user_data()
        .get::<LayerEffects>()
        .map_or(Resolved::NONE, LayerEffects::resolved)
}

impl Skarn {
    /// Runs the layer rules over `layer` (on `output`) unless the facts they read are those of the
    /// stored resolution. `true` when the effects changed, which has repainted the output.
    pub fn effects_evaluate_layer(&mut self, output: &Output, layer: &LayerSurface) -> bool {
        let data = LayerEffects::of(layer);
        let generation = self.effects.generation();
        let uses = self.effects.rules().layer_uses();
        let subject = self.layer_subject(output, layer, uses);
        let hash = self.effects.rules().layer_hash(&subject);
        let current = data.with(|stored| stored.stamp == Some((hash, generation)));
        if current {
            self.effects.count_skip();
            return false;
        }
        self.effects.count_layer();
        let resolution = resolve_layer(self.effects.rules(), &subject);
        let changed = data.with(|stored| {
            let changed = stored.resolution != resolution;
            stored.stamp = Some((hash, generation));
            stored.resolution = resolution;
            changed
        });
        if changed {
            self.ipc.touch(skarn_ipc::Topic::Layers);
            self.schedule_repaint_output(output);
        }
        changed
    }

    /// Every layer surface of every output is evaluated again (a reload).
    pub(super) fn effects_reevaluate_layers(&mut self) {
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        for output in outputs {
            let layers: Vec<LayerSurface> = layer_map_for_output(&output).layers().cloned().collect();
            for layer in &layers {
                self.effects_evaluate_layer(&output, layer);
            }
        }
    }
}
