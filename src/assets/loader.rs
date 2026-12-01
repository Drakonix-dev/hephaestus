use core::fmt;
use std::{
    any::Any, borrow::Cow, collections::HashMap, error::Error,
    marker::PhantomData, sync::Arc,
};

use bytes::Bytes;

use crate::assets::{
    Asset, AssetError, AssetLabel, AssetState, ErasedKey, GameAsset, INVARIANT,
    WeakHandle,
};

pub(super) type BuildFn =
    Box<dyn FnOnce(&Fetch) -> Result<Box<dyn Any>, AssetError> + Send>;

pub(super) trait ErasedLoader: Send + Sync + 'static {
    fn parse(
        self: Arc<Self>,
        desc: Box<dyn Any + Send>,
        label: AssetLabel,
        bytes: Option<Bytes>,
        deps: &mut Deps,
    ) -> Result<BuildFn, AssetError>;
}

pub trait Loader<A: Asset>: Send + Sync + 'static {
    type Desc: Descriptor;
    type Error: Error + Send + Sync + 'static;
    type Parsed: Send + 'static;

    fn build(
        &self,
        desc: &Self::Desc,
        parsed: Self::Parsed,
        fetch: &Fetch,
    ) -> Result<A::Built, Self::Error>;
    fn parse(
        &self,
        desc: &Self::Desc,
        bytes: Option<Bytes>,
        deps: &mut Deps,
    ) -> Result<Self::Parsed, Self::Error>;
}

pub(super) struct LoaderCell<A, L>(L, PhantomData<fn() -> A>);

impl<A, L> LoaderCell<A, L> {
    pub(super) fn new(l: L) -> Self {
        Self(l, PhantomData)
    }
}

impl<A, L> ErasedLoader for LoaderCell<A, L>
where
    A: Asset,
    L: Loader<A>,
{
    fn parse(
        self: Arc<Self>,
        desc: Box<dyn Any + Send>,
        label: AssetLabel,
        bytes: Option<Bytes>,
        deps: &mut Deps,
    ) -> Result<BuildFn, AssetError> {
        let desc = desc.downcast::<L::Desc>().expect(INVARIANT);
        let parsed = self.0.parse(&desc, bytes, deps).map_err(|source| {
            AssetError::Parse {
                asset: label.clone(),
                source: Box::new(source),
            }
        })?;

        Ok(Box::new(move |fetch| {
            self.0
                .build(&desc, parsed, fetch)
                .map(|b| -> Box<dyn Any> { Box::new(b) })
                .map_err(|source| AssetError::Build {
                    asset: label,
                    source: Box::new(source),
                })
        }))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AssetPath {
    pub scheme: Cow<'static, str>,
    pub path: Cow<'static, str>,
}

impl fmt::Display for AssetPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}://{}", self.scheme, self.path)
    }
}

impl From<&'static str> for AssetPath {
    fn from(s: &'static str) -> Self {
        match s.split_once("://") {
            Some((scheme, path)) => Self {
                scheme: scheme.into(),
                path: path.into(),
            },
            None => Self {
                scheme: "file".into(),
                path: s.into(),
            },
        }
    }
}

pub enum AssetData {
    Inline(Bytes),
    Path(AssetPath),
}

pub trait Descriptor: Send + 'static {
    fn deps(&self, _deps: &mut Deps) {}

    fn label(&self) -> Option<AssetLabel> {
        None
    }

    fn take_external(&mut self) -> Option<AssetData> {
        None
    }
}

pub enum DepKind {
    Optional,
    Required,
}

pub struct Deps {
    deps: HashMap<ErasedKey, DepKind>,
}

impl Deps {
    pub(super) fn new() -> Self {
        Self {
            deps: HashMap::new(),
        }
    }

    pub fn optional<A: Asset>(&mut self, handle: impl Into<WeakHandle<A>>) {
        self.deps
            .insert(handle.into().key().erased(), DepKind::Optional);
    }

    pub fn require<A: Asset>(&mut self, handle: impl Into<WeakHandle<A>>) {
        self.deps
            .insert(handle.into().key().erased(), DepKind::Required);
    }
}

pub struct Fetch<'a> {
    optional: HashMap<ErasedKey, Box<&'a dyn Any>>,
    required: HashMap<ErasedKey, Box<&'a dyn Any>>,
}

impl<'a> Fetch<'a> {
    pub fn get<A: GameAsset>(
        &self,
        handle: impl Into<WeakHandle<A>>,
    ) -> Result<&A::Built, AssetError> {
        self.get_built(handle)
    }

    pub fn get_optional<A: GameAsset>(
        &self,
        handle: impl Into<WeakHandle<A>>,
    ) -> Result<Option<&A::Built>, AssetError> {
        self.get_built_optional(handle)
    }

    // ------------------------------------------------------------------------

    pub(crate) fn get_built<A: Asset>(
        &self,
        handle: impl Into<WeakHandle<A>>,
    ) -> Result<&A::Built, AssetError> {
        let key = handle.into().key();
        let state = self
            .required
            .get(&key.erased())
            .ok_or_else(|| AssetError::UnknownDependency {
                dependency: AssetLabel::from(key),
            })?
            .downcast_ref::<AssetState<A::Built>>()
            .expect(INVARIANT);

        if let AssetState::Ready(built) = state {
            Ok(built)
        } else {
            panic!("required asset invariant violated")
        }
    }

    pub(crate) fn get_built_optional<A: Asset>(
        &self,
        handle: impl Into<WeakHandle<A>>,
    ) -> Result<Option<&A::Built>, AssetError> {
        let key = handle.into().key();
        let state = self
            .optional
            .get(&key.erased())
            .ok_or_else(|| AssetError::UnknownDependency {
                dependency: AssetLabel::from(key),
            })?
            .downcast_ref::<AssetState<A::Built>>()
            .expect(INVARIANT);

        match state {
            AssetState::Failed(err) => Err(AssetError::DependencyFailed {
                dependency: AssetLabel::from(key),
                source: err.clone(),
            }),
            AssetState::Pending => Ok(None),
            AssetState::Ready(built) => Ok(Some(built)),
        }
    }
}
