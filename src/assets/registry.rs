use std::{
    any::{TypeId, type_name},
    borrow::Cow,
    collections::{HashMap, hash_map::Entry},
    sync::Arc,
};

use crossbeam_channel::{Receiver, Sender};

use crate::assets::LoadJob;
use crate::assets::{
    Asset, AssetConfig, AssetData, AssetError, AssetLabel, AssetReader,
    AssetState, AssetStatus, BuildFn, Deps, Descriptor, ErasedKey,
    ErasedLoader, Fetch, FileReader, GameAsset, Guard, Handle, INVARIANT,
    InitError, Key, LoadError, Loader, LoaderCell, Pool, Priority, Readers,
    Route, Store, Stores, SubmitFn, WeakHandle, Workers, catch_panic,
    ticket::Allocators,
};

pub struct Registry {
    frx: Receiver<ErasedKey>,
    qrx: Receiver<QueuedAsset>,
    shared: Arc<Shared>,
    stores: Stores,
    _workers: Workers,
}

impl Registry {
    pub(crate) fn new(cfg: &AssetConfig) -> Result<Self, InitError> {
        let (ftx, frx) = crossbeam_channel::unbounded();
        let (qtx, qrx) = crossbeam_channel::unbounded();

        let mut readers = Readers::new();
        readers.register("file", FileReader::new(&cfg.root)?);

        let (pool, workers) = Pool::spawn(cfg);

        let shared = Shared {
            allocators: Allocators::default(),
            ftx,
            loaders: HashMap::new(),
            pool,
            qtx,
            readers,
        };

        Ok(Self {
            frx,
            qrx,
            shared: Arc::new(shared),
            stores: Stores::default(),
            _workers: workers,
        })
    }

    pub fn get<A: GameAsset>(
        &self,
        handle: impl Into<WeakHandle<A>>,
    ) -> Option<&AssetState<A::Built>> {
        self.get_built(handle)
    }

    pub(crate) fn get_built<A: Asset>(
        &self,
        handle: impl Into<WeakHandle<A>>,
    ) -> Option<&AssetState<A::Built>> {
        self.stores.get_built(&handle.into().key())
    }

    pub fn load<A: Asset, D: Descriptor>(
        &self,
        desc: D,
        priority: Priority,
    ) -> Result<Handle<A>, LoadError> {
        self.shared.load(desc, priority)
    }

    pub fn requester(&self) -> Requester {
        Requester {
            shared: self.shared.clone(),
        }
    }

    pub fn status<A: Asset>(
        &self,
        handle: impl Into<WeakHandle<A>>,
    ) -> Option<AssetStatus> {
        self.get_built(handle).map(|s| s.status())
    }

    // ------------------------------------------------------------------------

    pub fn register_reader(
        &mut self,
        scheme: impl Into<Cow<'static, str>>,
        reader: impl AssetReader,
    ) {
        let shared = Arc::get_mut(&mut self.shared)
            .expect("register before handing out requesters");
        shared.readers.register(scheme, reader)
    }

    pub fn register_loader<A, D, L>(&mut self, loader: L)
    where
        A: Asset,
        D: Descriptor,
        L: Loader<A, Desc = D>,
    {
        let shared = Arc::get_mut(&mut self.shared)
            .expect("register before handing out requesters");
        let entry =
            shared.loaders.entry((TypeId::of::<A>(), TypeId::of::<D>()));
        match entry {
            Entry::Occupied(_) => panic!(
                "duplicate loader for asset {} and descriptor {}",
                type_name::<A>(),
                type_name::<D>()
            ),
            Entry::Vacant(e) => {
                let _ = e.insert(Arc::new(LoaderCell::new(loader)));
                self.stores.init::<A>(shared.allocators.register::<A>());
            }
        }
    }

    // ------------------------------------------------------------------------

    pub(crate) fn process_queued_assets(&mut self) {
        while let Ok(freed) = self.frx.try_recv() {
            self.stores
                .get_erased(&freed.type_id)
                .unwrap_or_else(|| {
                    panic!("no store for {}: {}", freed.type_name, INVARIANT)
                })
                .free(freed);
        }

        while let Ok(queued) = self.qrx.try_recv() {
            (queued.apply)(&mut self.stores)
        }
    }
}

type ApplyFn = Box<dyn FnOnce(&mut Stores) + Send>;

struct QueuedAsset {
    apply: ApplyFn,
}

#[derive(Clone)]
pub struct Requester {
    shared: Arc<Shared>,
}

impl Requester {
    pub fn load<A: Asset, D: Descriptor>(
        &mut self,
        desc: D,
        priority: Priority,
    ) -> Result<Handle<A>, LoadError> {
        self.shared.load(desc, priority)
    }
}

struct Shared {
    allocators: Allocators,
    ftx: Sender<ErasedKey>,
    loaders: HashMap<(TypeId, TypeId), Arc<dyn ErasedLoader>>,
    pool: Pool,
    qtx: Sender<QueuedAsset>,
    readers: Readers,
}

impl Shared {
    fn load<A: Asset, D: Descriptor>(
        &self,
        mut desc: D,
        priority: Priority,
    ) -> Result<Handle<A>, LoadError> {
        let key = (TypeId::of::<A>(), TypeId::of::<D>());
        let loader = self
            .loaders
            .get(&key)
            .ok_or(LoadError::UnhandledAsset {
                asset: type_name::<A>(),
                desc: type_name::<D>(),
            })?
            .clone();

        let label = desc.label();
        let data = desc.take_external();
        let label = label.or_else(|| match &data {
            Some(AssetData::Path(p)) => Some(AssetLabel::from(p.to_string())),
            _ => None,
        });

        let route = Route::resolve(data, &self.readers)?;

        let t = self
            .allocators
            .get::<A>()
            .unwrap_or_else(|| panic!("no allocator for {}", type_name::<A>()))
            .alloc();

        let key = Key::new(t.id, t.generation);
        let handle = Handle(Arc::new(Guard::new(
            TypeId::of::<A>(),
            key,
            self.ftx.clone(),
        )));
        let label = label.unwrap_or_else(|| AssetLabel::from(handle.key()));

        let submit = self.get_submit_fn(handle.key(), label.clone());
        let job = LoadJob {
            desc: Box::new(desc),
            label,
            loader,
            submit,
        };

        self.pool.submit(route, job, priority);

        Ok(handle)
    }

    fn get_submit_fn<A: Asset>(
        &self,
        key: Key<A>,
        label: AssetLabel,
    ) -> SubmitFn {
        let tx = self.qtx.clone();

        Box::new(move |deps, result| {
            let apply: ApplyFn = Box::new(move |stores| {
                let state =
                    Shared::get_state::<A>(label, &deps, stores, result)
                        .unwrap_or_else(|err| {
                            AssetState::Failed(Arc::new(err))
                        });

                let store = stores
                    .get_erased(&TypeId::of::<A>())
                    .unwrap_or_else(|| {
                        panic!(
                            "no store for {}: {}",
                            type_name::<A>(),
                            INVARIANT
                        )
                    })
                    .as_any_mut()
                    .downcast_mut::<Store<A>>()
                    .expect(INVARIANT);

                store.set(&key, state)
            });

            let _ = tx.send(QueuedAsset { apply });
        })
    }

    fn get_state<A: Asset>(
        label: AssetLabel,
        deps: &Deps,
        stores: &Stores,
        result: Result<BuildFn, AssetError>,
    ) -> Result<AssetState<A::Built>, AssetError> {
        let fetch = Fetch::new(&deps, &stores)?;
        let built =
            result.and_then(|build| catch_panic(label, || build(&fetch)))?;

        Ok(AssetState::Ready(
            *built.downcast::<A::Built>().expect(INVARIANT),
        ))
    }
}
