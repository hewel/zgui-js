//! Strict resource workers do not depend on frame/reactive polling.
use super::*;
use std::{collections::BTreeMap, sync::mpsc};
use std::io;

use crate::image_policy::{
    BlobEntry,
    files::{self, FileAccess},
};

use super::input::Input;

pub(super) struct Tasks {
    ready: Rc<RefCell<Vec<(SourceKey, u64, Arrival)>>>,
    policy: crate::ImagePolicy,
    strict: RefCell<Option<Batch>>,
    live: RefCell<Vec<zgui_reactive::Task>>,
    active: Arc<std::sync::atomic::AtomicBool>,
    seen_blob_revocations: std::cell::Cell<u64>,
    #[cfg(test)]
    gates: RefCell<std::collections::VecDeque<mpsc::Receiver<()>>>,
}

struct Batch {
    sender: mpsc::Sender<(u64, SourceKey, u64, Arrival)>,
    receiver: mpsc::Receiver<(u64, SourceKey, u64, Arrival)>,
    waiting: usize,
    next: u64,
    arrived: BTreeMap<u64, (SourceKey, u64, Arrival)>,
    work: mpsc::Sender<Box<dyn FnOnce() + Send>>,
}

fn canonical_source(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('/') && !name.contains([':', '\\', '?', '#'])
        && name.split('/').all(|part| !part.is_empty() && part != "." && part != "..")
}

impl Tasks {
    pub(super) fn new(policy: crate::ImagePolicy) -> Rc<Self> {
        let strict = policy.strict.then(|| {
            let (sender, receiver) = mpsc::channel();
            let (work, jobs) = mpsc::channel::<Box<dyn FnOnce() + Send>>();
            let jobs = Arc::new(std::sync::Mutex::new(jobs));
            for _ in 0..2 {
                let jobs = Arc::clone(&jobs);
                std::thread::spawn(move || loop {
                    let job = jobs.lock().expect("resource job queue poisoned").recv();
                    match job { Ok(job) => job(), Err(_) => break }
                });
            }
            Batch { sender, receiver, waiting: 0, next: 0, arrived: BTreeMap::new(), work }
        });
        Rc::new(Self {
            ready: Rc::new(RefCell::new(Vec::new())), policy, strict: RefCell::new(strict),
            live: RefCell::new(Vec::new()),
            active: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            seen_blob_revocations: std::cell::Cell::new(0),
            #[cfg(test)]
            gates: RefCell::new(std::collections::VecDeque::new()),
        })
    }

    pub(super) fn strict(&self) -> bool { self.policy.strict }

    pub(super) fn restricted(&self) -> bool { self.policy.assets.is_some() }

    pub(super) fn policy(&self) -> &crate::ImagePolicy { &self.policy }

    pub(super) fn queued_decoded_bytes(&self) -> u64 {
        let arrival_bytes = |arrival: &Arrival| match arrival {
            Arrival::Variant(_, _, Ok(decoded)) => decoded.held_bytes(),
            _ => 0,
        };
        let ready: u64 = self
            .ready
            .borrow()
            .iter()
            .map(|(_, _, arrival)| arrival_bytes(arrival))
            .sum();
        let strict: u64 = self.strict.borrow().as_ref().map_or(0, |batch| {
            batch
                .arrived
                .values()
                .map(|(_, _, arrival)| arrival_bytes(arrival))
                .sum()
        });
        ready.saturating_add(strict)
    }

    pub(super) fn queued_decoded_buffers(&self) -> Vec<crate::budget::BufferIdentity> {
        let mut buffers = Vec::new();
        let mut push_arrival = |arrival: &Arrival| {
            if let Arrival::Variant(_, _, Ok(decoded)) = arrival {
                buffers.push(crate::budget::BufferIdentity::of_slice(
                    decoded.decoded.texels.as_slice(),
                ));
                for mip in &decoded.mips {
                    buffers.push(crate::budget::BufferIdentity::of_slice(
                        mip.texels.as_slice(),
                    ));
                }
            }
        };
        for (_, _, arrival) in self.ready.borrow().iter() {
            push_arrival(arrival);
        }
        if let Some(batch) = self.strict.borrow().as_ref() {
            for (_, _, arrival) in batch.arrived.values() {
                push_arrival(arrival);
            }
        }
        buffers
    }

    pub(super) fn svg_fonts(&self) -> Option<Arc<crate::image_policy::SvgFonts>> {
        self.policy.svg_fonts.clone()
    }

    pub(super) fn clear_blobs(&self) {
        if let Some(blobs) = &self.policy.blobs { blobs.clear(); }
    }

    pub(super) fn blobs_were_revoked(&self) -> bool {
        self.policy.blobs.as_ref().is_some_and(|blobs| {
            let revocations = blobs.revocations();
            self.seen_blob_revocations.replace(revocations) != revocations
        })
    }

    pub(super) fn owns_blob(&self, uri: &str) -> bool {
        self.policy.blobs.as_ref().is_some_and(|blobs| blobs.contains(uri))
    }

    pub(super) fn cancel(&self) {
        self.active.store(false, std::sync::atomic::Ordering::Release);
        for task in self.live.borrow_mut().drain(..) { task.cancel(); }
        self.ready.borrow_mut().clear();
        self.strict.borrow_mut().take();
    }

    pub(super) fn declarations(&self, limit: usize) -> (Vec<String>, u64) {
        let Some(assets) = &self.policy.assets else { return (Vec::new(), 0); };
        (assets.keys().take(limit).cloned().collect(), assets.len().saturating_sub(limit) as u64)
    }

    pub(super) fn policy_error(&self, key: &SourceKey) -> Option<io::Error> {
        match key {
            SourceKey::File(uri) => (!self.policy.files.permits(uri)).then(|| files::denied(uri)),
            SourceKey::Blob(uri) => (!self.owns_blob(uri)).then(|| missing_blob(uri)),
            SourceKey::Path(name) if self.policy.assets.as_ref().is_some_and(|assets| {
                !canonical_source(name) || !assets.contains_key(name)
            }) => Some(undeclared(name)),
            SourceKey::Bytes(name) if self.restricted() => Some(undeclared(name)),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(super) fn hold_next(&self) -> mpsc::Sender<()> {
        let (release, gate) = mpsc::channel();
        self.gates.borrow_mut().push_back(gate);
        release
    }
    pub(super) fn looks_scalable(&self, key: &SourceKey) -> bool {
        match self.input(key) {
            Input::Dynamic(bytes) => super::input::is_svg_bytes(&bytes),
            _ => false,
        }
    }

    pub(super) fn input(&self, key: &SourceKey) -> Input {
        match key {
            SourceKey::File(uri) => match &self.policy.files {
                access @ FileAccess::Live(_) => Input::External(access.clone()),
                access => access.fixture(uri).map_or_else(|| Input::Denied(files::denied(uri)), Input::Dynamic),
            },
            SourceKey::Blob(uri) => {
                match self
                    .policy
                    .blobs
                    .as_ref()
                    .and_then(|blobs| blobs.lookup_entry(uri))
                {
                    Some(BlobEntry::Encoded(bytes)) => Input::Dynamic(bytes),
                    Some(BlobEntry::RawRgba(blob)) => Input::RawRgba(blob),
                    None => Input::Denied(missing_blob(uri)),
                }
            }
            SourceKey::Path(name) => match &self.policy.assets {
                None => Input::UnrestrictedPath,
                Some(assets) => assets.get(name).filter(|_| canonical_source(name)).cloned()
                    .map_or_else(|| Input::Denied(undeclared(name)), Input::Package),
            },
            SourceKey::Bytes(name) if self.restricted() => Input::Denied(undeclared(name)),
            SourceKey::Bytes(url) => zgui_image::bytes_for_url(url).map_or_else(
                || Input::Denied(io::Error::new(io::ErrorKind::NotFound,
                    "the ImageBytes handle was dropped before the work ran")),
                Input::Registered,
            ),
        }
    }

    pub(super) fn start(self: &Rc<Self>, key: SourceKey, generation: u64, work: impl FnOnce(&SourceKey) -> Arrival + Send + 'static) {
        #[cfg(test)]
        let work = {
            let gate = self.gates.borrow_mut().pop_front();
            move |key: &SourceKey| {
                if let Some(gate) = gate { gate.recv().expect("test must release the native image worker"); }
                work(key)
            }
        };
        if let Some(batch) = self.strict.borrow_mut().as_mut() {
            batch.next += 1;
            let ticket = batch.next;
            batch.waiting += 1;
            let sender = batch.sender.clone();
            let active = Arc::clone(&self.active);
            // Starting here, rather than through spawn_local, avoids a throwaway RAF frame.
            let job = Box::new(move || {
                if !active.load(std::sync::atomic::Ordering::Acquire) { return; }
                let arrival = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&key)))
                    .unwrap_or_else(|_| Arrival::Probe(Err(zgui_image::DecodeError::Io(std::io::Error::other("native image worker panicked")))));
                if active.load(std::sync::atomic::Ordering::Acquire) {
                    let _ = sender.send((ticket, key, generation, arrival));
                }
            });
            batch.work.send(job).expect("native image worker queue disconnected");
        } else {
            let completed = Rc::clone(&self.ready);
            let work = zgui_reactive::blocking(move || {
                let arrival = work(&key);
                (key, generation, arrival)
            });
            let task = zgui_reactive::spawn_local(async move {
                let result = work.await;
                completed.borrow_mut().push(result);
            });
            let mut live = self.live.borrow_mut();
            live.retain(|task| !task.is_finished());
            live.push(task);
        }
    }

    pub(super) fn start_local(
        self: &Rc<Self>,
        key: SourceKey,
        generation: u64,
        future: impl std::future::Future<Output = Arrival> + 'static,
    ) {
        let completed = Rc::clone(&self.ready);
        let task = zgui_reactive::spawn_local(async move {
            let arrival = future.await;
            completed.borrow_mut().push((key, generation, arrival));
        });
        let mut live = self.live.borrow_mut();
        live.retain(|task| !task.is_finished());
        live.push(task);
    }

    pub(super) fn poll(&self) -> bool {
        let mut strict = self.strict.borrow_mut();
        let Some(batch) = strict.as_mut() else { return true; };
        while let Ok((ticket, key, generation, arrival)) = batch.receiver.try_recv() {
            batch.waiting -= 1;
            batch.arrived.insert(ticket, (key, generation, arrival));
        }
        if batch.waiting != 0 { return false; }
        // A partial batch is never observable, regardless of OS scheduling or codec speed.
        self.ready.borrow_mut().extend(std::mem::take(&mut batch.arrived).into_values());
        true
    }

    pub(super) fn has_ready(&self) -> bool { !self.ready.borrow().is_empty() }
    pub(super) fn take(&self) -> Vec<(SourceKey, u64, Arrival)> {
        self.live.borrow_mut().retain(|task| !task.is_finished());
        std::mem::take(&mut *self.ready.borrow_mut())
    }
}

impl Drop for Tasks {
    fn drop(&mut self) { self.cancel(); }
}

fn undeclared(name: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, format!("image source is not a declared package asset: {name}"))
}

pub(super) fn missing_blob(uri: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, format!("image handle is released or not owned by this session: {uri}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_rgba_probes_without_a_header_and_decodes_in_atlas_format_until_revoked() {
        use crate::ImageBlobs;
        use zgui_image::{DecodeError, Limits};

        let blobs = ImageBlobs::new(1);
        let tasks = Tasks::new(crate::ImagePolicy::package_assets([]).with_blobs(blobs.clone()));
        let expected = [128, 1, 0, 128, 0, 0, 0, 0, 12, 34, 56, 255];
        for (pixels, premultiplied) in [
            ([255, 2, 0, 128, 23, 45, 67, 0, 12, 34, 56, 255], false),
            (expected, true),
        ] {
            let src = blobs
                .register_raw_rgba(3, 1, Arc::new(pixels.to_vec()), premultiplied)
                .unwrap();
            let key = SourceKey::of(&src);
            assert!(blobs.lookup(&src).is_none(), "raw pixels are not encoded bytes");

            let probed = tasks
                .input(&key)
                .probe(&src, Limits::default(), None)
                .unwrap();
            assert_eq!((probed.size.width, probed.size.height), (3, 1));
            assert!(!probed.scalable);
            let decoded = tasks
                .input(&key)
                .decode(&src, 1, Limits::default(), None)
                .unwrap();
            assert_eq!(
                decoded.size, probed.size,
                "raw pixels retain their native extent"
            );
            assert_eq!(decoded.texels.as_slice(), expected);

            assert!(blobs.release(&src));
            assert!(!blobs.release(&src));
            assert!(tasks.blobs_were_revoked());
            assert!(matches!(
                tasks.input(&key).probe(&src, Limits::default(), None),
                Err(DecodeError::Io(error)) if error.kind() == io::ErrorKind::NotFound
            ));
        }
    }

    #[test]
    fn delayed_real_decodes_publish_as_one_complete_launch_ordered_batch() {
        let tasks = Tasks::new(crate::ImagePolicy::package_only([]));
        let (release, delayed) = mpsc::channel();
        let (finished, second_finished) = mpsc::channel();
        let raster = include_bytes!("../../tests/fixtures/red2x2.png");
        tasks.start(SourceKey::of("first.png"), 1, move |_| {
            delayed.recv().unwrap();
            Arrival::Variant(64, 1, zgui_image::decode_scaled(raster, 64, zgui_image::Limits::default())
                .map(|decoded| DecodedVariant { decoded, mips: Vec::new() }))
        });
        tasks.start(SourceKey::of("second.png"), 2, move |_| {
            let decoded = zgui_image::decode_scaled(raster, 64, zgui_image::Limits::default());
            finished.send(()).unwrap();
            Arrival::Variant(64, 2, decoded.map(|decoded| DecodedVariant { decoded, mips: Vec::new() }))
        });
        second_finished.recv_timeout(std::time::Duration::from_secs(30)).unwrap();
        assert!(!tasks.poll(), "the first decode is still deliberately delayed");
        assert!(tasks.take().is_empty(), "partial worker arrival must be unobservable");
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !tasks.poll() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        let published = tasks.take();
        assert_eq!(published.iter().map(|(key, _, _)| key.name()).collect::<Vec<_>>(), ["first.png", "second.png"]);
        for (_, _, arrival) in published {
            let Arrival::Variant(_, _, Ok(decoded)) = arrival else { panic!("real native decode failed"); };
            assert_eq!((decoded.decoded.size.width, decoded.decoded.size.height), (2, 2));
            assert_eq!(&decoded.decoded.texels[..4], &[255, 0, 0, 255]);
        }
    }

    #[test]
    fn queued_decoded_buffers_tracks_strict_arrived_and_ready_queues() {
        use crate::budget::BufferIdentity;

        let tasks = Tasks::new(crate::ImagePolicy::package_only([]));
        let (release_first, wait_first) = mpsc::channel();
        let (second_done_tx, second_done_rx) = mpsc::channel();
        let (first_id_tx, first_id_rx) = mpsc::channel();

        tasks.start(SourceKey::of("first.png"), 1, move |_| {
            wait_first.recv().unwrap();
            let base = Arc::new(vec![10u8; 16]);
            let base_id = BufferIdentity::of_slice(base.as_slice());
            first_id_tx.send(base_id).unwrap();
            Arrival::Variant(
                64,
                1,
                Ok(DecodedVariant {
                    decoded: zgui_image::Decoded {
                        size: Size::new(2, 2),
                        texels: base,
                    },
                    mips: Vec::new(),
                }),
            )
        });
        tasks.start(SourceKey::of("second.png"), 2, move |_| {
            let base = Arc::new(vec![20u8; 16]);
            let mip = Arc::new(vec![30u8; 4]);
            let ids = (
                BufferIdentity::of_slice(base.as_slice()),
                BufferIdentity::of_slice(mip.as_slice()),
            );
            second_done_tx.send(ids).unwrap();
            Arrival::Variant(
                64,
                2,
                Ok(DecodedVariant {
                    decoded: zgui_image::Decoded {
                        size: Size::new(2, 2),
                        texels: base,
                    },
                    mips: vec![zgui_image::Decoded {
                        size: Size::new(1, 1),
                        texels: mip,
                    }],
                }),
            )
        });

        let (second_base_id, second_mip_id) = second_done_rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .unwrap();
        // Wait until second.png's result is visible in strict `batch.arrived`.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while tasks.queued_decoded_bytes() == 0 {
            assert!(!tasks.poll());
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert!(!tasks.has_ready(), "strict batch must hold partial arrival out of Tasks::ready");
        let in_strict = tasks.queued_decoded_buffers();
        assert_eq!(in_strict, vec![second_base_id, second_mip_id]);
        assert_eq!(
            in_strict.iter().map(|b| b.len as u64).sum::<u64>(),
            tasks.queued_decoded_bytes()
        );

        // Release first.png and publish the completed batch into `Tasks::ready`.
        release_first.send(()).unwrap();
        let first_base_id = first_id_rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !tasks.poll() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert!(tasks.has_ready());
        let in_ready = tasks.queued_decoded_buffers();
        assert_eq!(in_ready, vec![first_base_id, second_base_id, second_mip_id]);
        assert_eq!(
            in_ready.iter().map(|b| b.len as u64).sum::<u64>(),
            tasks.queued_decoded_bytes()
        );

        let _ = tasks.take();
        assert!(tasks.queued_decoded_buffers().is_empty());
        assert_eq!(tasks.queued_decoded_bytes(), 0);
    }
}
