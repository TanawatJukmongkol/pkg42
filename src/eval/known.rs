//! What an evaluation learned: derivations and sources, nothing realised yet.
use crate::nar::Keep;
use nix_compat::derivation::{
    Derivation, DerivationBuilder, DerivationError, HashDerivationModuloLookup,
};
use nix_compat::nixhash::{NixHash, Sha256};
use nix_compat::store_path::{StorePath, StorePathName, StorePathRef};
use std::collections::HashMap;
use std::path::PathBuf;

/// A store path that can be produced without running a builder.
#[derive(Clone, Debug)]
pub enum Source {
    /// Copy of a tree, NAR-hashed.
    Tree {
        from: PathBuf,
        keep: Keep,
    },
    /// Copy of one file, non-executable.
    Flat {
        from: PathBuf,
    },
    Text {
        data: Vec<u8>,
        refs: Vec<StorePath>,
    },
    Url {
        url: String,
        hash: NixHash,
    },
    Tarball {
        url: String,
        nar_hash: [u8; 32],
    },
}

#[derive(Default)]
pub struct Known {
    drvs: HashMap<StorePath, (Sha256, Derivation)>,
    outputs: HashMap<StorePath, StorePath>,
    pub sources: HashMap<StorePath, Source>,
}

impl Known {
    pub fn drv(&self, p: &StorePath) -> Option<&Derivation> {
        self.drvs.get(p).map(|(_, d)| d)
    }

    /// The derivation that builds an output path.
    pub fn producer(&self, out: &StorePath) -> Option<&Derivation> {
        self.drv(self.outputs.get(out)?)
    }

    pub fn add(
        &mut self,
        name: &StorePathName,
        b: DerivationBuilder,
    ) -> Result<&Derivation, DerivationError> {
        let drv = b.build(name, &*self)?;
        let hdm = drv.as_unverified().hash_derivation_modulo(&*self)?;
        let key = drv.drv_path().to_owned();
        for (_, p) in drv.outputs().iter() {
            self.outputs.entry(p.clone()).or_insert_with(|| key.clone());
        }
        Ok(&self.drvs.entry(key).or_insert((hdm, drv)).1)
    }
}

impl HashDerivationModuloLookup for &Known {
    fn lookup_hdm(&self, p: &StorePathRef<'_>) -> Option<Sha256> {
        self.drvs.get(&p.to_owned()).map(|(h, _)| *h)
    }
}
