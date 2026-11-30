use crate::TypeIdHashBuilder;
use std::{
    any::TypeId,
    collections::{HashMap, HashSet},
};

pub use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet, FxHasher};

pub type TypeIdHashMap<V> = HashMap<TypeId, V, TypeIdHashBuilder>;
pub type TypeIdHashSet = HashSet<TypeId, TypeIdHashBuilder>;
