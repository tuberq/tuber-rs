use crate::parse::{get_bool, get_str, get_u64, parse_yaml_map, Fields};
use std::collections::BTreeMap;
use std::time::Instant;

/// A stat that these structs have no field for, so that those of a newer
/// server aren't lost. Each struct's `other` has them, by their names in JSON:
/// `time_ready_p95`.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(untagged))]
pub enum StatValue {
    Bool(bool),
    Int(u64),
    Float(f64),
    Text(String),
    /// `{0.001: 2, 0.005: 9}`: numbers, each with a number of seconds, in the
    /// order sent.
    Map(#[cfg_attr(feature = "serde", serde(with = "pairs"))] Vec<(String, StatValue)>),
}

impl StatValue {
    pub(crate) fn parse(value: &str) -> Self {
        // Quoted, so it's text, whatever it looks like.
        if let Some(text) = value.strip_prefix('"') {
            return Self::Text(text.strip_suffix('"').unwrap_or(text).to_string());
        }
        if let Some(map) = value.strip_prefix('{').and_then(|v| v.strip_suffix('}')) {
            let pairs = map.split(", ").filter_map(|pair| pair.split_once(": "));
            return Self::Map(pairs.map(|(k, v)| (k.to_string(), Self::parse(v))).collect());
        }
        if let Ok(value) = value.parse() {
            return Self::Bool(value);
        }
        if let Ok(value) = value.parse() {
            return Self::Int(value);
        }
        // Not just anything that parses as one: `inf` isn't JSON, and a hex
        // id may be all digits but for an `e`.
        match value.parse() {
            Ok(number) if value.chars().all(|c| c.is_ascii_digit() || c == '.' || c == '-') => Self::Float(number),
            _ => Self::Text(value.to_string()),
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(n) => Some(*n as f64),
            Self::Float(n) => Some(*n),
            _ => None,
        }
    }
}

/// A [`StatValue::Map`] as a map, with its order kept.
#[cfg(feature = "serde")]
mod pairs {
    use super::StatValue;
    use serde::de::{Deserializer, MapAccess, Visitor};
    use serde::ser::Serializer;

    pub fn serialize<S: Serializer>(pairs: &[(String, StatValue)], s: S) -> Result<S::Ok, S::Error> {
        s.collect_map(pairs.iter().map(|(k, v)| (k, v)))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<(String, StatValue)>, D::Error> {
        struct Pairs;
        impl<'de> Visitor<'de> for Pairs {
            type Value = Vec<(String, StatValue)>;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a map")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut pairs = Vec::new();
                while let Some(pair) = map.next_entry()? {
                    pairs.push(pair);
                }
                Ok(pairs)
            }
        }
        d.deserialize_map(Pairs)
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[allow(dead_code)]
pub struct ServerStats {
    pub version: String,
    pub uptime: u64,
    pub current_connections: u64,
    pub current_producers: u64,
    pub current_workers: u64,
    pub current_waiting: u64,
    /// A subset of `current_jobs_ready`, not a state of its own — the same
    /// relationship the per-tube counts have.
    pub current_jobs_urgent: u64,
    pub current_jobs_ready: u64,
    pub current_jobs_reserved: u64,
    pub current_jobs_delayed: u64,
    /// aft: jobs waiting for their group to complete (tuber 0.17.0). Stored as
    /// delayed with no deadline but counted apart from `current_jobs_delayed`,
    /// and out of reach of `peek-delayed` and `kick`. 0 from older servers and
    /// beanstalkd, which do not send it.
    #[cfg_attr(feature = "serde", serde(default))]
    pub current_jobs_held: u64,
    pub current_jobs_buried: u64,
    /// Groups a buried job holds up: those with a buried job and `aft:` jobs
    /// waiting on them, which wait until it's kicked or deleted (tuber
    /// 0.34.1). `stats-group` names a group's buried jobs. 0 from older
    /// servers and beanstalkd, which do not send it.
    #[cfg_attr(feature = "serde", serde(default))]
    pub current_groups_stuck: u64,
    /// Jobs put, one by one or in a `put-batch`: tuber counts each job a
    /// batch tried as a put.
    pub cmd_put: u64,
    /// Jobs reserved by `reserve` and `reserve-batch`. Before tuber 0.18.0 a
    /// `reserve-batch` added 1 here however many jobs it handed over; from
    /// 0.18.0 it adds each one, so this jumps on upgrading where workers
    /// batch.
    pub cmd_reserve: u64,
    pub cmd_reserve_with_timeout: u64,
    /// Ids deleted, one by one or in a `delete-batch`.
    pub cmd_delete: u64,
    /// `put-batch` commands, 1 each however many jobs they carried
    /// (tuber 0.18.0). Their jobs are in `cmd_put` too, which counts single
    /// puts as well, so the two don't give a batch's size. 0 from older
    /// servers and beanstalkd, which do not send it.
    #[cfg_attr(feature = "serde", serde(default))]
    pub cmd_put_batch: u64,
    /// `reserve-batch` commands, an empty one included (tuber 0.18.0).
    #[cfg_attr(feature = "serde", serde(default))]
    pub cmd_reserve_batch: u64,
    /// `delete-batch` commands (tuber 0.18.0).
    #[cfg_attr(feature = "serde", serde(default))]
    pub cmd_delete_batch: u64,
    pub job_timeouts: u64,
    /// Jobs put back because the connection holding them closed: a worker
    /// that died or quit mid-job (tuber 0.17.0-dev.4). With `job_timeouts`,
    /// the two ways a job goes back without its worker saying so. In memory
    /// on the server, so it starts at 0 when the server does; 0 from older
    /// servers and beanstalkd, which do not send it.
    #[cfg_attr(feature = "serde", serde(default))]
    pub job_disconnects: u64,
    /// Jobs put since the server started, and with `-b` the jobs it replayed
    /// from the WAL at the start. A restart starts it again, so it isn't the
    /// jobs the server has ever made: see [`jobs_created`](Self::jobs_created).
    pub total_jobs: u64,
    /// Jobs the server has ever created: the newest job's id, as ids go up by
    /// one and aren't reused (tuber 0.34.1). With `-b` the WAL keeps it, so a
    /// restart doesn't reset it, even with every job deleted. 0 from older
    /// servers and beanstalkd, which do not send it.
    #[cfg_attr(feature = "serde", serde(default))]
    pub total_jobs_created: u64,
    pub rusage_utime: f64,
    pub rusage_stime: f64,
    pub rusage_maxrss: u64,
    /// Threads that serve connections and run the queue: `--threads`, 1 by
    /// default (tuber 0.35.0). 0 from older servers and beanstalkd, which do
    /// not send it.
    #[cfg_attr(feature = "serde", serde(default))]
    pub threads: u64,
    /// How much of the last minute the threads spent running, averaged over
    /// them, in percent (tuber 0.35.0). A thread waiting for a WAL fsync
    /// counts as busy. Over 70, tuber's docs say another thread would help,
    /// unless `engine_busy_percent` is near 100.
    #[cfg_attr(feature = "serde", serde(default))]
    pub threads_busy_percent: u64,
    /// How much of the last minute the queue's engine spent on commands and
    /// ticks, in percent (tuber 0.35.0). It runs on one thread at a time
    /// however many there are, so near 100 another thread won't help.
    #[cfg_attr(feature = "serde", serde(default))]
    pub engine_busy_percent: u64,
    /// Seconds the threads have spent running since the server started,
    /// summed over them (tuber 0.35.0).
    #[cfg_attr(feature = "serde", serde(default))]
    pub threads_busy_seconds: f64,
    /// Seconds the engine has spent on commands and ticks since the server
    /// started (tuber 0.35.0).
    #[cfg_attr(feature = "serde", serde(default))]
    pub engine_busy_seconds: f64,
    pub draining: bool,
    pub max_job_size: u64,
    pub current_jobs_size: u64,
    pub max_jobs_size: u64,
    /// Most jobs one `put-batch` can carry (tuber 0.18.0). 0 means the server
    /// has no `put-batch`: beanstalkd would answer it `UNKNOWN_COMMAND` and
    /// then read the frame as commands, so check this before sending one.
    #[cfg_attr(feature = "serde", serde(default))]
    pub max_put_batch: u64,
    /// Largest `put-batch` frame in bytes: 16 MiB, or one job of
    /// `max_job_size` and its line if that's larger (tuber 0.18.0).
    #[cfg_attr(feature = "serde", serde(default))]
    pub max_put_batch_bytes: u64,
    /// Most jobs one `reserve-batch` can ask for (tuber 0.18.0; 0 before).
    #[cfg_attr(feature = "serde", serde(default))]
    pub max_reserve_batch: u64,
    /// Most ids one `delete-batch` can name (tuber 0.18.0; 0 before).
    #[cfg_attr(feature = "serde", serde(default))]
    pub max_delete_batch: u64,
    /// Recurring schedule entries held, across all owners.
    pub current_schedules: u64,
    /// Memory the schedule entries are charged against `max_jobs_size`,
    /// beside `current_jobs_size`. See [`memory_in_use`](Self::memory_in_use).
    pub current_schedules_size: u64,
    /// Seconds of silence before TCP keepalive probes start on a client
    /// connection; 0 when off.
    pub tcp_keepalive: u64,
    pub binlog_enabled: bool,
    /// True after a WAL write or fsync error: persistence is gone and puts are
    /// refused with `INTERNAL_ERROR` until restart. `binlog_enabled` and every
    /// `binlog_*` figure read as they do without `-b` then, so this is what
    /// tells a failed WAL from an in-memory server. Always false without `-b`,
    /// and from servers before tuber 0.16.0.
    pub binlog_failed: bool,
    pub binlog_total_bytes: u64,
    /// Largest WAL segment. Tuber keeps one back from `max_storage_bytes`; see
    /// [`storage_in_use`](Self::storage_in_use).
    #[cfg_attr(feature = "serde", serde(default))]
    pub binlog_max_size: u64,
    pub binlog_file_count: u64,
    pub binlog_current_index: u64,
    pub binlog_oldest_index: u64,
    pub toast_total_bytes: u64,
    pub toast_live_bytes: u64,
    pub toast_segments: u64,
    pub max_storage_bytes: u64,
    /// Jobs refused `OUT_OF_MEMORY`, for `max_jobs_size`, since the server
    /// started (tuber 0.28.0; 0 before).
    #[cfg_attr(feature = "serde", serde(default))]
    pub puts_refused_memory: u64,
    /// Jobs refused `OUT_OF_STORAGE`, for `max_storage_bytes`, since the
    /// server started (tuber 0.28.0; 0 before).
    #[cfg_attr(feature = "serde", serde(default))]
    pub puts_refused_storage: u64,
    pub toast_compactions_total: u64,
    pub toast_bodies_migrated_total: u64,
    pub toast_bodies_dropped_corrupted: u64,
    pub recovered_missing_bodies: u64,
    pub reclaimed_orphan_bodies: u64,
    pub reclaimed_stranded_bodies: u64,
    pub name: String,
    pub hostname: String,
    pub os: String,
    pub platform: String,
    pub processing_time_fast_threshold: f64,
    /// Everything else the server sent. See [`StatValue`].
    #[cfg_attr(feature = "serde", serde(flatten))]
    pub other: BTreeMap<String, StatValue>,
}

impl ServerStats {
    /// What `max_jobs_size` is measured against: job bodies plus recurring
    /// schedule entries. A put is refused `OUT_OF_MEMORY` when this would
    /// pass the limit, so it is the figure to compare with it, not
    /// `current_jobs_size` alone.
    pub fn memory_in_use(&self) -> u64 {
        self.current_jobs_size.saturating_add(self.current_schedules_size)
    }

    /// Disk in use and the limit puts have on it, as tuber 0.28.0's `/status`
    /// counts them for `storage_percent`, or `None` with no limit. In use is
    /// the WAL and the bodies. The limit is `max_storage_bytes` less one WAL
    /// segment, which tuber keeps back for the deletes and other changes that
    /// free room, so a put is refused `OUT_OF_STORAGE` once it won't fit in
    /// what's left, and every put once in use reaches it. Older tubers refuse
    /// puts by the same sum.
    pub fn storage_in_use(&self) -> Option<(u64, u64)> {
        // tuber's MIN_WAL_RESERVE: the least it keeps back, whatever the
        // segment size.
        const MIN_WAL_RESERVE: u64 = 64 * 1024;
        if self.max_storage_bytes == 0 {
            return None;
        }
        // A failed WAL writes nothing, so nothing is kept back for it.
        let reserve = match self.binlog_enabled {
            true => self.binlog_max_size.max(MIN_WAL_RESERVE),
            false => 0,
        };
        Some((
            self.binlog_total_bytes.saturating_add(self.toast_total_bytes),
            self.max_storage_bytes.saturating_sub(reserve),
        ))
    }

    /// Jobs refused for want of memory or disk since the server started
    /// (tuber 0.28.0; 0 before).
    pub fn puts_refused(&self) -> u64 {
        self.puts_refused_memory.saturating_add(self.puts_refused_storage)
    }

    /// Jobs the server has ever created: `total_jobs_created`, or from a
    /// server before tuber 0.34.1, and beanstalkd, `total_jobs`, the nearest
    /// they have, which a restart starts again.
    pub fn jobs_created(&self) -> u64 {
        // A server that sends it has created a job by the time it has put or
        // replayed one, so 0 is a server that doesn't, or one with no jobs.
        match self.total_jobs_created {
            0 => self.total_jobs,
            created => created,
        }
    }

    pub fn from_yaml(yaml: &str) -> Self {
        let mut m = Fields::parse(yaml);
        Self {
            version: m.str("version"),
            uptime: m.u64("uptime"),
            current_connections: m.u64("current-connections"),
            current_producers: m.u64("current-producers"),
            current_workers: m.u64("current-workers"),
            current_waiting: m.u64("current-waiting"),
            current_jobs_urgent: m.u64("current-jobs-urgent"),
            current_jobs_ready: m.u64("current-jobs-ready"),
            current_jobs_reserved: m.u64("current-jobs-reserved"),
            current_jobs_delayed: m.u64("current-jobs-delayed"),
            current_jobs_held: m.u64("current-jobs-held"),
            current_jobs_buried: m.u64("current-jobs-buried"),
            current_groups_stuck: m.u64("current-groups-stuck"),
            cmd_put: m.u64("cmd-put"),
            cmd_reserve: m.u64("cmd-reserve"),
            cmd_reserve_with_timeout: m.u64("cmd-reserve-with-timeout"),
            cmd_delete: m.u64("cmd-delete"),
            cmd_put_batch: m.u64("cmd-put-batch"),
            cmd_reserve_batch: m.u64("cmd-reserve-batch"),
            cmd_delete_batch: m.u64("cmd-delete-batch"),
            job_timeouts: m.u64("job-timeouts"),
            job_disconnects: m.u64("job-disconnects"),
            total_jobs: m.u64("total-jobs"),
            total_jobs_created: m.u64("total-jobs-created"),
            rusage_utime: m.f64("rusage-utime"),
            rusage_stime: m.f64("rusage-stime"),
            rusage_maxrss: m.u64("rusage-maxrss"),
            threads: m.u64("threads"),
            threads_busy_percent: m.u64("threads-busy-percent"),
            engine_busy_percent: m.u64("engine-busy-percent"),
            threads_busy_seconds: m.f64("threads-busy-seconds"),
            engine_busy_seconds: m.f64("engine-busy-seconds"),
            draining: m.bool("draining"),
            max_job_size: m.u64("max-job-size"),
            current_jobs_size: m.u64("current-jobs-size"),
            max_jobs_size: m.u64("max-jobs-size"),
            max_put_batch: m.u64("max-put-batch"),
            max_put_batch_bytes: m.u64("max-put-batch-bytes"),
            max_reserve_batch: m.u64("max-reserve-batch"),
            max_delete_batch: m.u64("max-delete-batch"),
            current_schedules: m.u64("current-schedules"),
            current_schedules_size: m.u64("current-schedules-size"),
            tcp_keepalive: m.u64("tcp-keepalive"),
            binlog_enabled: m.bool("binlog-enabled"),
            binlog_failed: m.bool("binlog-failed"),
            binlog_total_bytes: m.u64("binlog-total-bytes"),
            binlog_max_size: m.u64("binlog-max-size"),
            binlog_file_count: m.u64("binlog-file-count"),
            binlog_current_index: m.u64("binlog-current-index"),
            binlog_oldest_index: m.u64("binlog-oldest-index"),
            toast_total_bytes: m.u64("toast-total-bytes"),
            toast_live_bytes: m.u64("toast-live-bytes"),
            toast_segments: m.u64("toast-segments"),
            max_storage_bytes: m.u64("max-storage-bytes"),
            puts_refused_memory: m.u64("puts-refused-memory"),
            puts_refused_storage: m.u64("puts-refused-storage"),
            toast_compactions_total: m.u64("toast-compactions-total"),
            toast_bodies_migrated_total: m.u64("toast-bodies-migrated-total"),
            toast_bodies_dropped_corrupted: m.u64("toast-bodies-dropped-corrupted"),
            recovered_missing_bodies: m.u64("recovered-missing-bodies"),
            reclaimed_orphan_bodies: m.u64("reclaimed-orphan-bodies"),
            reclaimed_stranded_bodies: m.u64("reclaimed-stranded-bodies"),
            name: m.str("name"),
            hostname: m.str("hostname"),
            os: m.str("os"),
            platform: m.str("platform"),
            processing_time_fast_threshold: {
                let v = m.f64("processing-time-fast-threshold");
                if v > 0.0 { v } else { 0.1 }
            },
            other: m.rest(),
        }
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[allow(dead_code)]
pub struct TubeStats {
    pub name: String,
    pub current_jobs_urgent: u64,
    pub current_jobs_ready: u64,
    pub current_jobs_reserved: u64,
    pub current_jobs_delayed: u64,
    /// aft: jobs waiting for their group to complete (tuber 0.17.0). Stored as
    /// delayed with no deadline but counted apart from `current_jobs_delayed`,
    /// and out of reach of `peek-delayed` and `kick`. 0 from older servers and
    /// beanstalkd, which do not send it.
    #[cfg_attr(feature = "serde", serde(default))]
    pub current_jobs_held: u64,
    pub current_jobs_buried: u64,
    pub total_jobs: u64,
    pub current_using: u64,
    pub current_watching: u64,
    pub current_waiting: u64,
    pub total_reserves: u64,
    pub total_timeouts: u64,
    /// The tube's share of `ServerStats::job_disconnects`.
    #[cfg_attr(feature = "serde", serde(default))]
    pub total_disconnects: u64,
    pub total_buries: u64,
    pub oldest_ready_id: u64,
    pub oldest_ready_age: u64,
    pub oldest_delayed_age: u64,
    pub oldest_buried_age: u64,
    pub cmd_pause_tube: u64,
    pub pause: u64,
    pub pause_time_left: u64,
    pub bury_rate: f64,
    pub processing_time_ewma: f64,
    pub processing_time_min: f64,
    pub processing_time_max: f64,
    pub processing_time_samples: u64,
    pub processing_time_fast_threshold: f64,
    pub processing_time_ewma_fast: f64,
    pub processing_time_samples_fast: u64,
    pub processing_time_ewma_slow: f64,
    pub processing_time_samples_slow: u64,
    pub processing_time_p50: f64,
    pub processing_time_p95: f64,
    pub processing_time_p99: f64,
    pub queue_time_ewma: f64,
    pub queue_time_min: f64,
    pub queue_time_max: f64,
    pub queue_time_samples: u64,
    pub cmd_delete: u64,
    /// Puts whose `idp:` key matched a job already in the tube, by that job's
    /// state, so nothing was queued. A dedup against a **buried** job is the
    /// one to watch: nothing runs until that job is kicked, so a recurring
    /// put that keeps hitting it drops its work every time.
    ///
    /// tuber 0.30.0 and others before the change call these
    /// `total-idp-dedups-<state>`. Either name is read.
    pub total_deduped_ready: u64,
    pub total_deduped_reserved: u64,
    pub total_deduped_delayed: u64,
    pub total_deduped_buried: u64,
    /// Dedups against a cooldown tombstone (`idp:<key>:<ttl>`, job deleted).
    pub total_deduped_deleted: u64,
    /// Everything else the server sent. See [`StatValue`].
    #[cfg_attr(feature = "serde", serde(flatten))]
    pub other: BTreeMap<String, StatValue>,
}

impl TubeStats {
    pub fn current_total(&self) -> u64 {
        self.current_jobs_ready
            + self.current_jobs_reserved
            + self.current_jobs_delayed
            + self.current_jobs_held
            + self.current_jobs_buried
    }

    /// One of the numbers in [`other`](Self::other), such as
    /// `longest_time_ready`. `None` from a server that doesn't send it.
    pub fn number(&self, name: &str) -> Option<f64> {
        self.other.get(name)?.as_f64()
    }

    /// The groups the tube's recent run times fall into, such as quick jobs
    /// and slow ones: the median of each, in seconds, and its share of the
    /// jobs (tuber 0.25.0).
    pub fn run_time_groups(&self) -> Vec<(f64, f64)> {
        let Some(StatValue::Map(groups)) = self.other.get("time_reserved_groups") else {
            return Vec::new();
        };
        groups.iter().filter_map(|(median, share)| Some((median.parse().ok()?, share.as_f64()?))).collect()
    }

    /// True when the tube is paused and the pause has not yet elapsed.
    pub fn is_paused(&self) -> bool {
        self.pause_time_left > 0
    }

    pub fn from_yaml(yaml: &str) -> Self {
        let mut m = Fields::parse(yaml);
        Self {
            name: m.str("name"),
            current_jobs_urgent: m.u64("current-jobs-urgent"),
            current_jobs_ready: m.u64("current-jobs-ready"),
            current_jobs_reserved: m.u64("current-jobs-reserved"),
            current_jobs_delayed: m.u64("current-jobs-delayed"),
            current_jobs_held: m.u64("current-jobs-held"),
            current_jobs_buried: m.u64("current-jobs-buried"),
            total_jobs: m.u64("total-jobs"),
            current_using: m.u64("current-using"),
            current_watching: m.u64("current-watching"),
            current_waiting: m.u64("current-waiting"),
            total_reserves: m.u64("total-reserves"),
            total_timeouts: m.u64("total-timeouts"),
            total_disconnects: m.u64("total-disconnects"),
            total_buries: m.u64("total-buries"),
            oldest_ready_id: m.u64("oldest-ready-id"),
            oldest_ready_age: m.u64("oldest-ready-age"),
            oldest_delayed_age: m.u64("oldest-delayed-age"),
            oldest_buried_age: m.u64("oldest-buried-age"),
            cmd_pause_tube: m.u64("cmd-pause-tube"),
            pause: m.u64("pause"),
            pause_time_left: m.u64("pause-time-left"),
            bury_rate: m.f64("bury-rate"),
            processing_time_ewma: m.f64("processing-time-ewma"),
            processing_time_min: m.f64("processing-time-min"),
            processing_time_max: m.f64("processing-time-max"),
            processing_time_samples: m.u64("processing-time-samples"),
            processing_time_fast_threshold: m.f64("processing-time-fast-threshold"),
            processing_time_ewma_fast: m.f64("processing-time-ewma-fast"),
            processing_time_samples_fast: m.u64("processing-time-samples-fast"),
            processing_time_ewma_slow: m.f64("processing-time-ewma-slow"),
            processing_time_samples_slow: m.u64("processing-time-samples-slow"),
            processing_time_p50: m.f64("processing-time-p50"),
            processing_time_p95: m.f64("processing-time-p95"),
            processing_time_p99: m.f64("processing-time-p99"),
            queue_time_ewma: m.f64("queue-time-ewma"),
            queue_time_min: m.f64("queue-time-min"),
            queue_time_max: m.f64("queue-time-max"),
            queue_time_samples: m.u64("queue-time-samples"),
            cmd_delete: m.u64("cmd-delete"),
            total_deduped_ready: m.u64_renamed("total-deduped-ready", "total-idp-dedups-ready"),
            total_deduped_reserved: m.u64_renamed("total-deduped-reserved", "total-idp-dedups-reserved"),
            total_deduped_delayed: m.u64_renamed("total-deduped-delayed", "total-idp-dedups-delayed"),
            total_deduped_buried: m.u64_renamed("total-deduped-buried", "total-idp-dedups-buried"),
            total_deduped_deleted: m.u64_renamed("total-deduped-deleted", "total-idp-dedups-deleted"),
            other: m.rest(),
        }
    }
}

/// A buried job, as `list-jobs` gives it (tuber 0.31.0): its stats, and when
/// and why it was buried. Not its body, which `peek` gives.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct BuriedJob {
    pub id: u64,
    pub tube: String,
    /// When it was buried, in RFC 3339 and UTC:
    /// `2026-12-15T14:03:11.482019553Z`. No two jobs have the same, so it's
    /// also a place in the list: see [`BuriedFilter::after`].
    ///
    /// [`BuriedFilter::after`]: crate::BuriedFilter::after
    pub buried_at: String,
    /// The reason the bury gave, or tuber's own (`timeout`, `disconnect`).
    pub bury_reason: Option<String>,
    pub pri: u64,
    /// Seconds since it was put, not since it was buried.
    pub age: u64,
    pub delay: u64,
    pub ttr: u64,
    pub reserves: u64,
    pub timeouts: u64,
    pub disconnects: u64,
    pub releases: u64,
    pub buries: u64,
    pub kicks: u64,
    /// Everything else the server sent: `loss_streak`, and the tags it was put
    /// with, such as `group`. See [`StatValue`].
    #[cfg_attr(feature = "serde", serde(flatten))]
    pub other: BTreeMap<String, StatValue>,
}

impl BuriedJob {
    /// Parse a line of the list: `42 tube=emails pri=100 …`. `None` if it
    /// doesn't start with a job's id.
    pub fn from_line(line: &str) -> Option<Self> {
        let (id, fields) = line.split_once(' ').unwrap_or((line, ""));
        let id = id.parse().ok()?;
        let mut m = Fields::words(fields);
        // Names, even if they're all digits. Nothing in the line says so, as
        // it isn't quoted as it is in `stats-job`.
        let tags: Vec<_> = ["idempotency-key", "group", "after-group", "concurrency-key", "rate-key"]
            .into_iter()
            .filter_map(|key| Some((key.replace('-', "_"), StatValue::Text(m.take(key)?.to_string()))))
            .collect();
        Some(Self {
            id,
            tube: m.str("tube"),
            buried_at: m.str("buried-at"),
            bury_reason: m.take("bury-reason").map(str::to_string),
            pri: m.u64("pri"),
            age: m.u64("age"),
            delay: m.u64("delay"),
            ttr: m.u64("ttr"),
            reserves: m.u64("reserves"),
            timeouts: m.u64("timeouts"),
            disconnects: m.u64("disconnects"),
            releases: m.u64("releases"),
            buries: m.u64("buries"),
            kicks: m.u64("kicks"),
            other: m.rest().into_iter().chain(tags).collect(),
        })
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[allow(dead_code)]
pub struct JobStats {
    pub id: u64,
    pub tube: String,
    pub state: String,
    pub pri: u64,
    pub age: u64,
    pub delay: u64,
    pub ttr: u64,
    pub time_left: u64,
    pub time_reserved: u64,
    pub reserves: u64,
    pub timeouts: u64,
    /// Times this job went back because the connection holding it closed.
    /// Unlike `timeouts`, the server keeps it in memory only, so it restarts
    /// from 0 when the server does.
    #[cfg_attr(feature = "serde", serde(default))]
    pub disconnects: u64,
    pub releases: u64,
    pub buries: u64,
    pub kicks: u64,
    pub idempotency_key: String,
    pub idempotency_ttl: u64,
    pub group: String,
    pub after_group: String,
    pub concurrency_key: String,
    pub concurrency_limit: u64,
    pub file: u64,
    /// Everything else the server sent. See [`StatValue`].
    #[cfg_attr(feature = "serde", serde(flatten))]
    pub other: BTreeMap<String, StatValue>,
}

impl JobStats {
    pub fn from_yaml(yaml: &str) -> Self {
        let mut m = Fields::parse(yaml);
        Self {
            id: m.u64("id"),
            tube: m.str("tube"),
            state: m.str("state"),
            pri: m.u64("pri"),
            age: m.u64("age"),
            delay: m.u64("delay"),
            ttr: m.u64("ttr"),
            time_left: m.u64("time-left"),
            time_reserved: m.u64("time-reserved"),
            reserves: m.u64("reserves"),
            timeouts: m.u64("timeouts"),
            disconnects: m.u64("disconnects"),
            releases: m.u64("releases"),
            buries: m.u64("buries"),
            kicks: m.u64("kicks"),
            idempotency_key: m.str("idempotency-key"),
            idempotency_ttl: m.u64("idempotency-ttl"),
            group: m.str("group"),
            after_group: m.str("after-group"),
            concurrency_key: m.str("concurrency-key"),
            concurrency_limit: m.u64("concurrency-limit"),
            file: m.u64("file"),
            other: m.rest(),
        }
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[allow(dead_code)]
pub struct GroupStats {
    pub name: String,
    pub ready: u64,
    pub reserved: u64,
    pub delayed: u64,
    pub buried: u64,
    /// The buried jobs' ids, oldest bury first, at most 50: `buried` counts
    /// them all (tuber 0.34.1). Each holds up the group's `aft:` jobs until
    /// it's kicked or deleted. Empty from older servers, which do not send it.
    #[cfg_attr(feature = "serde", serde(default))]
    pub buried_jobs: Vec<u64>,
    pub waiting_jobs: u64,
    /// Everything else the server sent. See [`StatValue`].
    #[cfg_attr(feature = "serde", serde(flatten))]
    pub other: BTreeMap<String, StatValue>,
}

impl GroupStats {
    pub fn from_yaml(yaml: &str) -> Self {
        let mut m = Fields::parse(yaml);
        Self {
            name: m.str("name"),
            ready: m.u64("ready"),
            reserved: m.u64("reserved"),
            delayed: m.u64("delayed"),
            buried: m.u64("buried"),
            buried_jobs: m.u64_list("buried-jobs"),
            waiting_jobs: m.u64("waiting-jobs"),
            other: m.rest(),
        }
    }
}

/// A `con:` key: how many of its jobs may run at once, and how many are
/// (tuber 0.22.0).
#[derive(Clone, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ConStats {
    pub key: String,
    /// The limit in force: `con-set`'s if it has one, else the strictest its
    /// jobs declare. 0 pauses the key.
    pub limit: u64,
    /// True when `con-set` set the limit, rather than the key's jobs.
    pub limit_set: bool,
    /// The least time between starts of the key's jobs, in milliseconds; 0
    /// for none. Deprecated in tuber 0.24.0, for `rate:` keys.
    pub interval: u64,
    /// How much of the interval is left, in milliseconds.
    pub interval_left: u64,
    /// Jobs reserved. tuber 0.30.0 and others before the change call it
    /// `running`. Either name is read.
    pub reserved: u64,
    pub ready: u64,
}

impl ConStats {
    pub fn from_yaml(yaml: &str) -> Self {
        let m = parse_yaml_map(yaml);
        Self {
            key: get_str(&m, "key"),
            limit: get_u64(&m, "limit"),
            limit_set: get_bool(&m, "limit-set"),
            interval: get_u64(&m, "interval"),
            interval_left: get_u64(&m, "interval-left"),
            reserved: get_u64(&m, if m.contains_key("reserved") { "reserved" } else { "running" }),
            ready: get_u64(&m, "ready"),
        }
    }
}

/// A `rate:` key: how often its jobs may start (tuber 0.24.0).
#[derive(Clone, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RateStats {
    pub key: String,
    /// The least time between starts of the key's jobs, in milliseconds; 0
    /// for none, which holds nothing back.
    pub interval: u64,
    /// How much of the interval is left, in milliseconds.
    pub interval_left: u64,
    pub ready: u64,
}

impl RateStats {
    pub fn from_yaml(yaml: &str) -> Self {
        let m = parse_yaml_map(yaml);
        Self {
            key: get_str(&m, "key"),
            interval: get_u64(&m, "interval"),
            interval_left: get_u64(&m, "interval-left"),
            ready: get_u64(&m, "ready"),
        }
    }
}

/// The job an `idp:` key names in a tube (tuber 0.23.0).
#[derive(Clone, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct IdpStats {
    pub tube: String,
    pub key: String,
    pub id: u64,
    /// The job's state, or `deleted` while the key's TTL outlasts the job.
    pub state: String,
    /// Seconds until a deleted job's key is free again; 0 for a live job.
    pub cooldown_left: u64,
}

impl IdpStats {
    pub fn from_yaml(yaml: &str) -> Self {
        let m = parse_yaml_map(yaml);
        Self {
            tube: get_str(&m, "tube"),
            key: get_str(&m, "key"),
            id: get_u64(&m, "id"),
            state: get_str(&m, "state"),
            cooldown_left: get_u64(&m, "cooldown-left"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real `stats-tube` output for a paused tube.
    const PAUSED_TUBE: &str = "---
name: \"active_job_goodreads\"
current-jobs-urgent: 0
current-jobs-ready: 2543
current-jobs-reserved: 0
current-jobs-delayed: 0
current-jobs-buried: 0
total-jobs: 30577
current-using: 0
current-watching: 18
current-waiting: 0
oldest-ready-id: 278276622
oldest-ready-age: 84940
oldest-delayed-age: 0
oldest-buried-age: 0
cmd-delete: 28034
cmd-pause-tube: 1
pause: 3600
pause-time-left: 3316
total-reserves: 28089
total-timeouts: 54
total-buries: 0
bury-rate: 0.000000
processing-time-ewma: 0.002992
processing-time-min: 0.000832
processing-time-max: 77.396080
processing-time-samples: 28034
processing-time-fast-threshold: 0.100000
processing-time-ewma-fast: 0.002625
processing-time-samples-fast: 27867
processing-time-ewma-slow: 6.209128
processing-time-samples-slow: 167
processing-time-p50: 0.006194
processing-time-p95: 0.223164
processing-time-p99: 0.469719
queue-time-ewma: 9621.553614
queue-time-min: 0.000008
queue-time-max: 52790.799139
queue-time-samples: 28089
";

    #[test]
    fn parses_pause_fields() {
        let t = TubeStats::from_yaml(PAUSED_TUBE);
        assert_eq!(t.name, "active_job_goodreads");
        assert_eq!(t.cmd_pause_tube, 1);
        assert_eq!(t.pause, 3600);
        assert_eq!(t.pause_time_left, 3316);
        assert!(t.is_paused());
    }

    #[test]
    fn not_paused_when_no_time_left() {
        // A tube that was paused earlier but has since resumed still reports
        // cmd-pause-tube and pause, but pause-time-left drops to 0.
        let yaml = "---\nname: \"x\"\ncmd-pause-tube: 4\npause: 60\npause-time-left: 0\n";
        let t = TubeStats::from_yaml(yaml);
        assert_eq!(t.pause, 60);
        assert!(!t.is_paused());
    }

    #[test]
    fn parses_timing_extremes_and_samples() {
        let t = TubeStats::from_yaml(PAUSED_TUBE);
        assert_eq!(t.processing_time_samples, 28034);
        assert_eq!(t.queue_time_samples, 28089);
        assert_eq!(t.bury_rate, 0.0);
        assert!((t.processing_time_min - 0.000832).abs() < 1e-9);
        assert!((t.processing_time_max - 77.396080).abs() < 1e-6);
        assert!((t.processing_time_fast_threshold - 0.1).abs() < 1e-9);
        assert!((t.queue_time_max - 52790.799139).abs() < 1e-6);
    }

    #[test]
    fn parses_idp_dedups_by_state() {
        let yaml = "---\nname: \"splat.maintenance\"\ntotal-idp-dedups-ready: 4\n\
                    total-idp-dedups-reserved: 3\ntotal-idp-dedups-delayed: 2\n\
                    total-idp-dedups-buried: 70\ntotal-idp-dedups-deleted: 1\n";
        let t = TubeStats::from_yaml(yaml);
        assert_eq!(t.total_deduped_ready, 4);
        assert_eq!(t.total_deduped_reserved, 3);
        assert_eq!(t.total_deduped_delayed, 2);
        assert_eq!(t.total_deduped_buried, 70);
        assert_eq!(t.total_deduped_deleted, 1);
        assert!(t.other.is_empty(), "{:?}", t.other);

        let renamed = TubeStats::from_yaml(&yaml.replace("total-idp-dedups-", "total-deduped-"));
        assert_eq!(format!("{renamed:?}"), format!("{t:?}"));
    }

    /// Fields are found by name, since they come in no fixed order, and one
    /// that isn't known is kept.
    #[test]
    fn a_buried_jobs_line_is_read_by_name() {
        let job = BuriedJob::from_line(
            "42 tube=emails pri=100 delay=0 ttr=120 age=9120 bury-reason=Net::ReadTimeout \
             buried-at=2026-12-15T14:03:11.482019553Z reserves=3 timeouts=0 disconnects=1 \
             loss-streak=0 releases=2 buries=1 kicks=0 group=2026 new=a=b",
        )
        .unwrap();
        assert_eq!((job.id, job.tube.as_str(), job.pri, job.age, job.ttr), (42, "emails", 100, 9120, 120));
        assert_eq!(job.buried_at, "2026-12-15T14:03:11.482019553Z");
        assert_eq!(job.bury_reason.as_deref(), Some("Net::ReadTimeout"));
        assert_eq!((job.reserves, job.disconnects, job.releases, job.buries), (3, 1, 2, 1));
        assert_eq!(job.other["loss_streak"], StatValue::Int(0));
        assert_eq!(job.other["group"], StatValue::Text("2026".into()), "a name, not a number");
        assert_eq!(job.other["new"], StatValue::Text("a=b".into()), "split at the first =");

        let bare = BuriedJob::from_line("57 tube=emails buried-at=2026-12-15T14:05:40Z").unwrap();
        assert_eq!((bare.id, bare.bury_reason), (57, None));
        assert_eq!(BuriedJob::from_line("emails"), None);
    }

    /// `running` until tuber gave it the name the other stats have.
    #[test]
    fn a_con_keys_reserved_jobs_are_read_under_either_name() {
        for name in ["reserved", "running"] {
            let con = ConStats::from_yaml(&format!("---\nkey: \"api\"\nlimit: 4\n{name}: 3\nready: 2\n"));
            assert_eq!((con.limit, con.reserved, con.ready), (4, 3, 2), "{name}");
        }
    }

    /// tuber 0.17.0's held count: aft: jobs waiting on their group. They are
    /// in no other count, so the total has to add them or a tube full of them
    /// reads as empty.
    #[test]
    fn parses_held_jobs_into_the_tube_total() {
        let yaml = "---\nname: \"q\"\ncurrent-jobs-ready: 2\ncurrent-jobs-delayed: 3\n\
                    current-jobs-held: 7\ncurrent-jobs-buried: 1\n";
        let t = TubeStats::from_yaml(yaml);
        assert_eq!(t.current_jobs_held, 7);
        assert_eq!(t.current_jobs_delayed, 3, "held is not part of delayed");
        assert_eq!(t.current_total(), 13);
    }

    #[test]
    fn parses_server_held_jobs() {
        let s = ServerStats::from_yaml("---\ncurrent-jobs-delayed: 3\ncurrent-jobs-held: 7\n");
        assert_eq!(s.current_jobs_held, 7);
        assert_eq!(s.current_jobs_delayed, 3);
    }

    /// Older tuber servers and beanstalkd do not send the field.
    #[test]
    fn held_defaults_to_zero_when_absent() {
        assert_eq!(TubeStats::from_yaml(PAUSED_TUBE).current_jobs_held, 0);
        assert_eq!(ServerStats::from_yaml("---\nversion: 1.13\n").current_jobs_held, 0);
    }

    /// `total-jobs` starts again at a restart, and counts the jobs replayed
    /// as well as those put; tuber 0.34.1's `total-jobs-created` doesn't.
    #[test]
    fn jobs_created_is_the_count_a_restart_keeps() {
        let s = ServerStats::from_yaml(
            "---\ntotal-jobs: 120\ntotal-jobs-created: 30577\ncurrent-groups-stuck: 2\n",
        );
        assert_eq!((s.total_jobs, s.total_jobs_created), (120, 30577));
        assert_eq!(s.jobs_created(), 30577);
        assert_eq!(s.current_groups_stuck, 2);
        assert!(s.other.is_empty(), "{:?}", s.other);
    }

    /// Older servers and beanstalkd send neither, and `total_jobs` is the
    /// nearest they have.
    #[test]
    fn jobs_created_falls_back_to_total_jobs() {
        let s = ServerStats::from_yaml("---\nversion: 1.13\ntotal-jobs: 120\n");
        assert_eq!((s.total_jobs_created, s.current_groups_stuck), (0, 0));
        assert_eq!(s.jobs_created(), 120);
    }

    /// tuber 0.35.0 says how busy its threads and its engine have been.
    #[test]
    fn parses_how_busy_the_threads_are() {
        let s = ServerStats::from_yaml(
            "---\nthreads: 2\nthreads-busy-percent: 74\nengine-busy-percent: 31\n\
             threads-busy-seconds: 12.500000\nengine-busy-seconds: 3.250000\n",
        );
        assert_eq!((s.threads, s.threads_busy_percent, s.engine_busy_percent), (2, 74, 31));
        assert_eq!((s.threads_busy_seconds, s.engine_busy_seconds), (12.5, 3.25));
        assert!(s.other.is_empty(), "{:?}", s.other);

        let older = ServerStats::from_yaml("---\nversion: 0.34.1\n");
        assert_eq!((older.threads, older.threads_busy_percent, older.engine_busy_percent), (0, 0, 0));
    }

    /// tuber 0.34.1 names a group's buried jobs, as a YAML flow list.
    #[test]
    fn parses_a_groups_buried_jobs() {
        let yaml = "---\nname: \"batch-1\"\nready: 1\nreserved: 0\ndelayed: 0\nburied: 2\n\
                    buried-jobs: [42, 57]\nwaiting-jobs: 3\n";
        let g = GroupStats::from_yaml(yaml);
        assert_eq!(g.name, "batch-1");
        assert_eq!((g.ready, g.buried, g.waiting_jobs), (1, 2, 3));
        assert_eq!(g.buried_jobs, vec![42, 57]);
        assert!(g.other.is_empty(), "{:?}", g.other);

        let none = GroupStats::from_yaml("---\nname: \"b\"\nburied: 0\nburied-jobs: []\n");
        assert!(none.buried_jobs.is_empty());
        let older = GroupStats::from_yaml("---\nname: \"b\"\nburied: 2\nwaiting-jobs: 1\n");
        assert!(older.buried_jobs.is_empty());
        assert_eq!(older.buried, 2);
    }

    /// A field this client has no name for is kept, as the other stats keep
    /// theirs, so a newer server's show up in `tuber-cli stats-group`.
    #[test]
    fn group_stats_keep_fields_they_do_not_know() {
        let g = GroupStats::from_yaml("---\nname: \"b\"\nburied: 0\noldest-age: 12\n");
        assert_eq!(g.other["oldest_age"], StatValue::Int(12));
    }

    #[test]
    fn parses_disconnects_at_each_level() {
        assert_eq!(ServerStats::from_yaml("---\njob-disconnects: 5\n").job_disconnects, 5);
        assert_eq!(TubeStats::from_yaml("---\ntotal-disconnects: 3\n").total_disconnects, 3);
        assert_eq!(JobStats::from_yaml("---\ndisconnects: 2\n").disconnects, 2);
        // Servers before tuber 0.17.0-dev.4 don't count them.
        assert_eq!(TubeStats::from_yaml(PAUSED_TUBE).total_disconnects, 0);
    }

    #[test]
    fn parses_batch_counters_and_limits() {
        let s = ServerStats::from_yaml(
            "---\ncmd-put: 5000\ncmd-put-batch: 5\ncmd-reserve-batch: 12\n\
             cmd-delete-batch: 9\nmax-put-batch: 1000\nmax-put-batch-bytes: 16777216\n\
             max-reserve-batch: 1000\nmax-delete-batch: 1000\n",
        );
        assert_eq!(s.cmd_put, 5000);
        assert_eq!(
            (s.cmd_put_batch, s.cmd_reserve_batch, s.cmd_delete_batch),
            (5, 12, 9)
        );
        assert_eq!(s.max_put_batch, 1000);
        assert_eq!(s.max_put_batch_bytes, 16_777_216);
        assert_eq!(s.max_reserve_batch, 1000);
        assert_eq!(s.max_delete_batch, 1000);
    }

    /// Servers before tuber 0.18.0, and beanstalkd, send none of them. A 0
    /// `max_put_batch` is how a client tells it can't send `put-batch`.
    #[test]
    fn batch_fields_default_to_zero_when_absent() {
        let s = ServerStats::from_yaml("---\nversion: 1.13\ncmd-put: 40\n");
        assert_eq!(
            (s.cmd_put_batch, s.cmd_reserve_batch, s.cmd_delete_batch),
            (0, 0, 0)
        );
        assert_eq!(
            (s.max_put_batch, s.max_put_batch_bytes, s.max_reserve_batch, s.max_delete_batch),
            (0, 0, 0, 0)
        );
    }

    #[test]
    fn parses_schedule_and_keepalive_server_fields() {
        let yaml = "---\ncurrent-jobs-size: 1000\nmax-jobs-size: 10000\n\
                    tcp-keepalive: 60\ncurrent-schedules: 9\ncurrent-schedules-size: 4600\n";
        let s = ServerStats::from_yaml(yaml);
        assert_eq!(s.current_schedules, 9);
        assert_eq!(s.current_schedules_size, 4600);
        assert_eq!(s.tcp_keepalive, 60);
        // Schedule entries are charged against max-jobs-size beside job bodies.
        assert_eq!(s.memory_in_use(), 5600);
    }

    /// After a WAL failure every binlog-* figure is 0, as without -b; only
    /// binlog-failed tells the two apart.
    #[test]
    fn parses_binlog_failed() {
        let failed = ServerStats::from_yaml("---\nbinlog-enabled: false\nbinlog-failed: true\n");
        assert!(!failed.binlog_enabled && failed.binlog_failed);
        let in_memory = ServerStats::from_yaml("---\nbinlog-enabled: false\nbinlog-failed: false\n");
        assert!(!in_memory.binlog_failed);
        // Servers before tuber 0.16.0 don't report it.
        assert!(!ServerStats::from_yaml("---\nbinlog-enabled: true\n").binlog_failed);
    }

    /// The figures tuber 0.28.0's `/status` gives as `storage_percent`: one
    /// WAL segment comes off the limit, or 64 KiB if segments are smaller.
    #[test]
    fn storage_in_use_is_what_status_counts() {
        let yaml = "---\nmax-storage-bytes: 1000000000\nbinlog-total-bytes: 300000000\n\
                    toast-total-bytes: 336000000\nbinlog-max-size: 10485760\nbinlog-enabled: true\n\
                    puts-refused-memory: 3\nputs-refused-storage: 4\n";
        let s = ServerStats::from_yaml(yaml);
        assert_eq!(s.storage_in_use(), Some((636_000_000, 1_000_000_000 - 10_485_760)));
        assert_eq!((s.puts_refused_memory, s.puts_refused_storage, s.puts_refused()), (3, 4, 7));
        assert!(!s.other.contains_key("binlog_max_size"), "not kept twice");

        let small = ServerStats { binlog_max_size: 4096, ..s.clone() };
        assert_eq!(small.storage_in_use(), Some((636_000_000, 1_000_000_000 - 65_536)));
        let failed = ServerStats { binlog_enabled: false, binlog_failed: true, ..s.clone() };
        assert_eq!(failed.storage_in_use(), Some((636_000_000, 1_000_000_000)), "nothing kept back");
        let tiny = ServerStats { max_storage_bytes: 1_000, ..s.clone() };
        assert_eq!(tiny.storage_in_use(), Some((636_000_000, 0)));
        let unlimited = ServerStats { max_storage_bytes: 0, ..s };
        assert_eq!(unlimited.storage_in_use(), None);
        // Before tuber 0.28.0.
        assert_eq!(ServerStats::from_yaml("---\ncmd-put: 4\n").puts_refused(), 0);
    }

    /// From a tuber 0.26.0: what has no field of its own is kept, and what has
    /// one isn't in there twice.
    #[test]
    fn keeps_the_stats_it_has_no_field_for() {
        let t = TubeStats::from_yaml(
            "---\nname: \"q\"\ntotal-jobs: 7\nlongest-time-ready: 12\ntime-ready-p95: 0.250000\n\
             time-ready-within: {0.001: 2, 1: 5, 86400: 7}\ntime-reserved-groups: {0.035: 0.689, 5.82: 0.311}\n\
             time-reserved-recent: {}\nfancy: true\nlabel: \"12\"\nserial: 1e5\nodd: inf\n",
        );
        let int = StatValue::Int;
        let text = |s: &str| StatValue::Text(s.to_string());
        let map = |pairs: &[(&str, StatValue)]| {
            StatValue::Map(pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect())
        };
        let expected = [
            ("fancy", StatValue::Bool(true)),
            ("label", text("12")),
            ("longest_time_ready", int(12)),
            ("odd", text("inf")),
            ("serial", text("1e5")),
            ("time_ready_p95", StatValue::Float(0.25)),
            ("time_ready_within", map(&[("0.001", int(2)), ("1", int(5)), ("86400", int(7))])),
            ("time_reserved_groups", map(&[("0.035", StatValue::Float(0.689)), ("5.82", StatValue::Float(0.311))])),
            ("time_reserved_recent", map(&[])),
        ];
        assert_eq!(t.other, expected.into_iter().map(|(k, v)| (k.to_string(), v)).collect());

        assert_eq!(t.number("longest_time_ready"), Some(12.0));
        assert_eq!(t.number("time_ready_p95"), Some(0.25));
        assert_eq!(t.number("label"), None, "text isn't a number");
        assert_eq!(t.run_time_groups(), [(0.035, 0.689), (5.82, 0.311)]);

        let old = TubeStats::from_yaml(PAUSED_TUBE);
        assert!(old.other.is_empty(), "{:?}", old.other);
        assert_eq!(old.number("longest_time_ready"), None);
        assert!(old.run_time_groups().is_empty());
    }

    #[test]
    fn missing_pause_fields_default_to_unpaused() {
        // beanstalkd and older tuber builds may omit these entirely.
        let t = TubeStats::from_yaml("---\nname: \"x\"\ncurrent-jobs-ready: 1\n");
        assert_eq!(t.pause, 0);
        assert_eq!(t.pause_time_left, 0);
        assert!(!t.is_paused());
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Snapshot {
    pub server: ServerStats,
    pub tubes: Vec<TubeStats>,
    /// The `con:` keys with settings, by name. Empty from a server without
    /// them: beanstalkd, or tuber before 0.22.0.
    #[cfg_attr(feature = "serde", serde(default))]
    pub cons: Vec<ConStats>,
    /// The `rate:` keys with an interval, by name (tuber 0.24.0).
    #[cfg_attr(feature = "serde", serde(default))]
    pub rates: Vec<RateStats>,
    /// Keys the server has past those in `cons` and `rates`, which hold a
    /// limited number.
    #[cfg_attr(feature = "serde", serde(default))]
    pub keys_omitted: usize,
    #[cfg_attr(feature = "serde", serde(skip, default = "Instant::now"))]
    pub fetched_at: Instant,
}

impl Snapshot {
    /// A snapshot taken now, of a server with no keys set.
    pub fn new(server: ServerStats, tubes: Vec<TubeStats>) -> Self {
        Self {
            server,
            tubes,
            cons: Vec::new(),
            rates: Vec::new(),
            keys_omitted: 0,
            fetched_at: Instant::now(),
        }
    }
}
