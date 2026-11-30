use crate::TypeIdHashBuilder;
use std::{any::TypeId, collections};

pub use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet, FxHasher};

pub type TypeIdHashMap<V> = collections::HashMap<TypeId, V, TypeIdHashBuilder>;
pub type TypeIdHashSet = collections::HashSet<TypeId, TypeIdHashBuilder>;
