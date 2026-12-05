use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::{
    Arc, Condvar, Mutex, OnceLock, RwLock,
    atomic::{AtomicUsize, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::action_space::{CLAIM_ACTION_COUNT, SELF_KONG_ACTION_COUNT, TILE_KIND_COUNT};
use super::features::{
    BotFeaturesV2, EVENT_FEATURE_COUNT_V4, EVENT_SEQUENCE_LENGTH_V4, FeatureVersion,
    SCALAR_FEATURE_COUNT_V3, SCALAR_FEATURE_COUNT_V4, discard_event_feature_count_v2,
    discard_sequence_length_v2, tile_plane_count_v3, tile_plane_count_v4,
};
use super::neural::NeuralDecisionScores;

pub const GPU_MODEL_PREFIX: &str = "gpu:";
pub const WIRE_ITEM_BYTES_V3: usize = 24 * 34 + 18 * 4 + 32 * 3; // 816 + 72 + 96 = 984 bytes
pub const WIRE_ITEM_BYTES_V4: usize = 30 * 34 + 4 * 34 * 2 + 26 * 4 + 128 * 4; // 1020 + 272 + 104 + 512 = 1908 bytes
pub const WIRE_ITEM_BYTES: usize = WIRE_ITEM_BYTES_V3;
pub const WIRE_RESP_FLOATS: usize = 34 + 7 + 3 + 2 + 1 + 1 + 3 + 3 * 34; // 153 f32 = 612 bytes

pub fn parse_gpu_model_id(path: &Path) -> Option<u32> {
    let s = path.to_str()?;
    let rest = s.strip_prefix(GPU_MODEL_PREFIX)?;
    rest.parse::<u32>().ok()
}

enum InferStream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
}

impl Read for InferStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for InferStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            #[cfg(unix)]
            Self::Unix(s) => s.flush(),
        }
    }
}

struct ReplySlot {
    result: Mutex<Option<Option<NeuralDecisionScores>>>,
    cv: Condvar,
}

impl ReplySlot {
    fn new() -> Self {
        Self {
            result: Mutex::new(None),
            cv: Condvar::new(),
        }
    }

    fn reset(&self) {
        let mut guard = self.result.lock().expect("reply slot lock poisoned");
        *guard = None;
    }

    fn deliver(&self, value: Option<NeuralDecisionScores>) {
        let mut guard = self.result.lock().expect("reply slot lock poisoned");
        *guard = Some(value);
        self.cv.notify_one();
    }

    fn wait(&self) -> Option<NeuralDecisionScores> {
        let mut guard = self.result.lock().expect("reply slot lock poisoned");
        loop {
            if let Some(val) = guard.take() {
                return val;
            }
            guard = self.cv.wait(guard).expect("reply slot wait poisoned");
        }
    }
}

thread_local! {
    static THREAD_REPLY_SLOT: Arc<ReplySlot> = Arc::new(ReplySlot::new());
}

struct PendingReq {
    model_id: u32,
    payload: Vec<u8>,
    reply: Arc<ReplySlot>,
}

struct QueueState {
    pending: Vec<PendingReq>,
    closed: bool,
}

struct BatchInferClient {
    state: Mutex<QueueState>,
    cv: Condvar,
    max_batch: usize,
    feature_version: FeatureVersion,
    active_workers: AtomicUsize,
    total_calls: AtomicUsize,
    total_batches: AtomicUsize,
    dispatcher: Mutex<Option<JoinHandle<()>>>,
}

static GLOBAL_CLIENT: OnceLock<RwLock<Option<Arc<BatchInferClient>>>> = OnceLock::new();

fn global_slot() -> &'static RwLock<Option<Arc<BatchInferClient>>> {
    GLOBAL_CLIENT.get_or_init(|| RwLock::new(None))
}

pub fn active_feature_version() -> FeatureVersion {
    global_slot()
        .read()
        .expect("global client lock poisoned")
        .as_ref()
        .map(|c| c.feature_version)
        .unwrap_or(FeatureVersion::V3)
}

fn pack_features_v3(features: &BotFeaturesV2) -> Option<Vec<u8>> {
    let plane_len = tile_plane_count_v3() * TILE_KIND_COUNT;
    let scalar_len = SCALAR_FEATURE_COUNT_V3;
    if features.tile_planes.len() != plane_len || features.scalar_features.len() != scalar_len {
        return None;
    }
    let mut buf = vec![0_u8; WIRE_ITEM_BYTES_V3];
    for (i, &v) in features.tile_planes.iter().enumerate() {
        buf[i] = (v * 4.0).round().clamp(0.0, 4.0) as u8;
    }
    let mut offset = plane_len;
    for &s in &features.scalar_features {
        buf[offset..offset + 4].copy_from_slice(&s.to_le_bytes());
        offset += 4;
    }
    let seq_len = discard_sequence_length_v2().min(32);
    let event_dim = discard_event_feature_count_v2();
    for slot in 0..seq_len {
        let base = slot * event_dim;
        if base + event_dim > features.discard_sequence.len() {
            break;
        }
        let slice = &features.discard_sequence[base..base + event_dim];
        let mut tile_code = 0_u8;
        for t in 0..TILE_KIND_COUNT {
            if slice[t] > 0.5 {
                tile_code = (t + 1) as u8;
                break;
            }
        }
        let mut seat_code = 0_u8;
        for s in 0..4 {
            if slice[TILE_KIND_COUNT + s] > 0.5 {
                seat_code = (s + 1) as u8;
                break;
            }
        }
        let latest = if slice[39] > 0.5 { 1_u8 } else { 0_u8 };
        buf[offset + slot * 3] = tile_code;
        buf[offset + slot * 3 + 1] = seat_code;
        buf[offset + slot * 3 + 2] = latest;
    }
    Some(buf)
}

fn pack_features_v4(features: &BotFeaturesV2) -> Option<Vec<u8>> {
    let total_plane_len = tile_plane_count_v4() * TILE_KIND_COUNT;
    let discrete_plane_len = 30 * TILE_KIND_COUNT;
    let scalar_len = SCALAR_FEATURE_COUNT_V4;
    if features.tile_planes.len() != total_plane_len || features.scalar_features.len() != scalar_len
    {
        return None;
    }
    let mut buf = vec![0_u8; WIRE_ITEM_BYTES_V4];
    for (i, &v) in features.tile_planes[..discrete_plane_len].iter().enumerate() {
        buf[i] = (v * 4.0).round().clamp(0.0, 4.0) as u8;
    }
    let mut offset = discrete_plane_len;
    for &v in &features.tile_planes[discrete_plane_len..total_plane_len] {
        let q = (v * 1000.0).round().clamp(0.0, 1000.0) as u16;
        buf[offset..offset + 2].copy_from_slice(&q.to_le_bytes());
        offset += 2;
    }
    for &s in &features.scalar_features {
        buf[offset..offset + 4].copy_from_slice(&s.to_le_bytes());
        offset += 4;
    }
    let seq_len = EVENT_SEQUENCE_LENGTH_V4;
    let event_dim = EVENT_FEATURE_COUNT_V4;
    for slot in 0..seq_len {
        let base = slot * event_dim;
        if base + event_dim > features.discard_sequence.len() {
            break;
        }
        let slice = &features.discard_sequence[base..base + event_dim];
        if slice[47] <= 0.5 {
            continue;
        }
        let mut tile_code = 0_u8;
        for t in 0..TILE_KIND_COUNT {
            if slice[t] > 0.5 {
                tile_code = (t + 1) as u8;
                break;
            }
        }
        let mut seat_code = 0_u8;
        for s in 0..4 {
            if slice[TILE_KIND_COUNT + s] > 0.5 {
                seat_code = (s + 1) as u8;
                break;
            }
        }
        let mut kind_code = 0_u8;
        for k in 0..7 {
            if slice[38 + k] > 0.5 {
                kind_code = (k + 1) as u8;
                break;
            }
        }
        let latest = if slice[46] > 0.5 { 1_u8 } else { 0_u8 };
        buf[offset + slot * 4] = tile_code;
        buf[offset + slot * 4 + 1] = seat_code;
        buf[offset + slot * 4 + 2] = kind_code;
        buf[offset + slot * 4 + 3] = latest;
    }
    Some(buf)
}

fn unpack_scores(bytes: &[u8], feature_version: FeatureVersion) -> NeuralDecisionScores {
    let mut floats = [0.0_f32; WIRE_RESP_FLOATS];
    for (i, chunk) in bytes.chunks_exact(4).take(WIRE_RESP_FLOATS).enumerate() {
        floats[i] = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
    }
    let mut discard_logits = [0.0_f32; TILE_KIND_COUNT];
    discard_logits.copy_from_slice(&floats[0..34]);
    let mut claim_logits = [0.0_f32; CLAIM_ACTION_COUNT];
    claim_logits.copy_from_slice(&floats[34..41]);
    let mut self_kong_logits = [0.0_f32; SELF_KONG_ACTION_COUNT];
    self_kong_logits.copy_from_slice(&floats[41..44]);
    let hu_logits = [floats[44], floats[45]];
    let value_for_risk = floats[46];
    let qualifying_fan_value = floats[47];
    let opponent_tenpai_logits = [floats[48], floats[49], floats[50]];
    let mut opponent_risk_logits = [[0.0_f32; TILE_KIND_COUNT]; 3];
    let mut risk_logits = [f32::NEG_INFINITY; TILE_KIND_COUNT];
    for opp in 0..3 {
        let base = 51 + opp * TILE_KIND_COUNT;
        opponent_risk_logits[opp].copy_from_slice(&floats[base..base + TILE_KIND_COUNT]);
        for t in 0..TILE_KIND_COUNT {
            risk_logits[t] = risk_logits[t].max(opponent_risk_logits[opp][t]);
        }
    }
    NeuralDecisionScores {
        feature_version,
        discard_logits,
        claim_logits,
        self_kong_logits,
        hu_logits,
        value_for_risk,
        qualifying_fan_value,
        risk_logits,
        opponent_tenpai_logits,
        opponent_risk_logits,
    }
}

fn open_infer_stream(endpoint: &Path) -> Result<InferStream, String> {
    let endpoint_str = endpoint.to_string_lossy();
    if let Some(addr) = endpoint_str.strip_prefix("tcp:") {
        let stream = TcpStream::connect(addr)
            .map_err(|e| format!("failed to connect GPU infer TCP {addr}: {e}"))?;
        let _ = stream.set_nodelay(true);
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .map_err(|e| format!("set_read_timeout failed: {e}"))?;
        stream
            .set_write_timeout(Some(Duration::from_secs(60)))
            .map_err(|e| format!("set_write_timeout failed: {e}"))?;
        return Ok(InferStream::Tcp(stream));
    }

    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;
        let stream = UnixStream::connect(endpoint)
            .map_err(|e| format!("failed to connect GPU infer socket {}: {e}", endpoint.display()))?;
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .map_err(|e| format!("set_read_timeout failed: {e}"))?;
        stream
            .set_write_timeout(Some(Duration::from_secs(60)))
            .map_err(|e| format!("set_write_timeout failed: {e}"))?;
        Ok(InferStream::Unix(stream))
    }
    #[cfg(not(unix))]
    {
        Err(format!(
            "Unix socket '{}' is not supported on Windows; pass 'tcp:127.0.0.1:<port>' instead",
            endpoint.display()
        ))
    }
}

pub fn connect_unix_socket(
    socket_path: &Path,
    max_batch: usize,
    active_workers: usize,
) -> Result<(), String> {
    connect_unix_socket_with_version(socket_path, max_batch, active_workers, FeatureVersion::V3)
}

pub fn connect_unix_socket_with_version(
    socket_path: &Path,
    max_batch: usize,
    active_workers: usize,
    feature_version: FeatureVersion,
) -> Result<(), String> {
    let mut stream = open_infer_stream(socket_path)?;
    let item_bytes = match feature_version {
        FeatureVersion::V4 => WIRE_ITEM_BYTES_V4,
        _ => WIRE_ITEM_BYTES_V3,
    };

    let client = Arc::new(BatchInferClient {
        state: Mutex::new(QueueState {
            pending: Vec::with_capacity(max_batch * 2),
            closed: false,
        }),
        cv: Condvar::new(),
        max_batch: max_batch.max(1),
        feature_version,
        active_workers: AtomicUsize::new(active_workers.max(1)),
        total_calls: AtomicUsize::new(0),
        total_batches: AtomicUsize::new(0),
        dispatcher: Mutex::new(None),
    });

    let client_bg = Arc::clone(&client);
    let handle = thread::Builder::new()
        .name("gpu-batch-infer".to_string())
        .spawn(move || {
            let mut req_buf = Vec::<u8>::with_capacity(8 + client_bg.max_batch * item_bytes);
            let mut resp_buf = Vec::<u8>::with_capacity(client_bg.max_batch * WIRE_RESP_FLOATS * 4);
            let max_coalesce = Duration::from_micros(250);

            loop {
                let batch = {
                    let mut guard = client_bg.state.lock().expect("batch queue lock poisoned");
                    let mut coalesce_start: Option<Instant> = None;
                    loop {
                        let active = client_bg.active_workers.load(Ordering::Acquire);
                        let target = ((active * 3) / 4).max(1).min(client_bg.max_batch);
                        if guard.pending.len() >= target
                            || (guard.closed && !guard.pending.is_empty())
                        {
                            break;
                        }
                        if guard.closed && guard.pending.is_empty() {
                            let _ = stream.write_all(&[0_u8; 8]);
                            let _ = stream.flush();
                            return;
                        }
                        if guard.pending.is_empty() {
                            coalesce_start = None;
                            guard = client_bg.cv.wait(guard).expect("batch cv wait poisoned");
                        } else {
                            let started = *coalesce_start.get_or_insert_with(Instant::now);
                            if started.elapsed() >= max_coalesce {
                                break;
                            }
                            // Yield briefly without hitting Windows' 15.6ms wait_timeout timer tick.
                            drop(guard);
                            thread::yield_now();
                            guard = client_bg.state.lock().expect("batch queue lock poisoned");
                        }
                    }
                    let take = guard.pending.len().min(client_bg.max_batch * 2);
                    guard.pending.drain(..take).collect::<Vec<_>>()
                };

                let mut groups: Vec<(u32, Vec<PendingReq>)> = Vec::with_capacity(4);
                for req in batch {
                    if let Some((_, list)) = groups.iter_mut().find(|(id, _)| *id == req.model_id) {
                        list.push(req);
                    } else {
                        groups.push((req.model_id, vec![req]));
                    }
                }

                let mut io_failed = false;
                for (model_id, reqs) in groups {
                    let count = reqs.len();
                    if io_failed {
                        for r in reqs {
                            r.reply.deliver(None);
                        }
                        continue;
                    }
                    req_buf.clear();
                    req_buf.extend_from_slice(&model_id.to_le_bytes());
                    req_buf.extend_from_slice(&(count as u32).to_le_bytes());
                    for r in &reqs {
                        req_buf.extend_from_slice(&r.payload);
                    }
                    if stream.write_all(&req_buf).is_err() {
                        io_failed = true;
                        for r in reqs {
                            r.reply.deliver(None);
                        }
                        continue;
                    }
                    let resp_bytes = count * WIRE_RESP_FLOATS * 4;
                    resp_buf.resize(resp_bytes, 0);
                    if stream.read_exact(&mut resp_buf).is_err() {
                        io_failed = true;
                        for r in reqs {
                            r.reply.deliver(None);
                        }
                        continue;
                    }
                    client_bg.total_calls.fetch_add(count, Ordering::Relaxed);
                    client_bg.total_batches.fetch_add(1, Ordering::Relaxed);
                    for (i, r) in reqs.into_iter().enumerate() {
                        let start = i * WIRE_RESP_FLOATS * 4;
                        let scores = unpack_scores(
                            &resp_buf[start..start + WIRE_RESP_FLOATS * 4],
                            client_bg.feature_version,
                        );
                        r.reply.deliver(Some(scores));
                    }
                }
                if io_failed {
                    let mut guard = client_bg.state.lock().expect("batch queue lock poisoned");
                    guard.closed = true;
                    for r in guard.pending.drain(..) {
                        r.reply.deliver(None);
                    }
                    return;
                }
            }
        })
        .map_err(|e| format!("failed spawning gpu-batch-infer thread: {e}"))?;

    *client.dispatcher.lock().expect("dispatcher lock poisoned") = Some(handle);
    *global_slot().write().expect("global client lock poisoned") = Some(client);
    Ok(())
}

pub fn worker_finished() {
    let client = global_slot()
        .read()
        .expect("global client lock poisoned")
        .clone();
    if let Some(client) = client {
        let prev = client.active_workers.fetch_sub(1, Ordering::AcqRel);
        if prev <= 1 {
            client.active_workers.store(1, Ordering::Release);
        }
        client.cv.notify_one();
    }
}

pub fn shutdown_and_stats() -> (usize, usize) {
    let client = global_slot()
        .write()
        .expect("global client lock poisoned")
        .take();
    let Some(client) = client else {
        return (0, 0);
    };
    {
        let mut guard = client.state.lock().expect("batch queue lock poisoned");
        guard.closed = true;
        client.cv.notify_all();
    }
    if let Some(handle) = client.dispatcher.lock().expect("dispatcher lock poisoned").take() {
        let _ = handle.join();
    }
    (
        client.total_calls.load(Ordering::Relaxed),
        client.total_batches.load(Ordering::Relaxed),
    )
}

pub(crate) fn infer_via_gpu_client(
    model_id: u32,
    features: &BotFeaturesV2,
) -> Option<NeuralDecisionScores> {
    let client = global_slot()
        .read()
        .expect("global client lock poisoned")
        .clone()?;
    let payload = match client.feature_version {
        FeatureVersion::V4 => pack_features_v4(features)?,
        _ => pack_features_v3(features)?,
    };
    THREAD_REPLY_SLOT.with(|slot| {
        slot.reset();
        {
            let mut guard = client.state.lock().expect("batch queue lock poisoned");
            if guard.closed {
                return None;
            }
            guard.pending.push(PendingReq {
                model_id,
                payload,
                reply: Arc::clone(slot),
            });
            let active = client.active_workers.load(Ordering::Acquire);
            let target = ((active * 3) / 4).max(1).min(client.max_batch);
            if guard.pending.len() >= target || guard.pending.len() == 1 {
                client.cv.notify_one();
            }
        }
        slot.wait()
    })
}
