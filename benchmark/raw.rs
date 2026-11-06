//! Bounded, session-clock observations. Summaries and acceptance are derived data.
use crate::{hid::TargetEvent, visual::VisualPacket};
use std::{
    fmt::Write as _,
    io,
    sync::{Arc, Mutex},
    time::Instant,
};

const LIMIT: usize = 1_000_000;

#[derive(Clone, Default)]
pub struct RawLog(Option<Arc<Mutex<Recording>>>);

struct Recording {
    origin: Instant,
    overflowed: bool,
    inputs: Vec<Submission>,
    frames: Vec<(u64, Option<VisualPacket>)>,
    events: Vec<(u64, crate::hid::TargetPayload)>,
    windows: Vec<Window>,
    capture_offset_us: Option<u64>,
}

struct Submission {
    start: u64,
    end: u64,
    input: Input,
    error: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub enum Input {
    Key(u16, bool),
    /// Backend-native absolute coordinates and normalized trajectory parameter.
    Move {
        u: f64,
        x: f64,
        y: f64,
    },
    Reset,
}

struct Window {
    kind: &'static str,
    start: u64,
    end: Option<u64>,
    trajectory: Option<([f64; 2], [f64; 2], u64)>,
}

pub struct Scope {
    log: RawLog,
    pub id: Option<usize>,
}
impl Drop for Scope {
    fn drop(&mut self) {
        if let (Some(log), Some(id)) = (&self.log.0, self.id)
            && let Ok(mut log) = log.lock()
        {
            let end = log.us(Instant::now());
            log.windows[id].end = Some(end);
        }
    }
}

impl Recording {
    fn us(&self, at: Instant) -> u64 {
        at.saturating_duration_since(self.origin)
            .as_micros()
            .min(u64::MAX as u128) as u64
    }
    fn check(&mut self, length: usize) -> io::Result<()> {
        if length >= LIMIT {
            self.overflowed = true;
        }
        if self.overflowed {
            Err(io::Error::other(
                "Raw recording limit reached; results are incomplete",
            ))
        } else {
            Ok(())
        }
    }
}

impl RawLog {
    pub fn new(enabled: bool) -> Self {
        Self(enabled.then(|| {
            Arc::new(Mutex::new(Recording {
                origin: Instant::now(),
                overflowed: false,
                inputs: Vec::new(),
                frames: Vec::new(),
                events: Vec::new(),
                windows: Vec::new(),
                capture_offset_us: None,
            }))
        }))
    }
    fn with(&self, f: impl FnOnce(&mut Recording) -> io::Result<()>) -> io::Result<()> {
        if let Some(log) = &self.0 {
            f(&mut *log
                .lock()
                .map_err(|_| io::Error::other("Raw recording lock poisoned"))?)?;
        }
        Ok(())
    }
    pub fn capture_started(&self, at: Instant) -> io::Result<()> {
        self.with(|log| {
            log.capture_offset_us = Some(log.us(at));
            Ok(())
        })
    }
    pub fn submit(&self, input: Input, send: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let start = Instant::now();
        let result = send();
        let end = Instant::now();
        let recorded = self.with(|log| {
            log.check(log.inputs.len())?;
            log.inputs.push(Submission {
                start: log.us(start),
                end: log.us(end),
                input,
                error: result.as_ref().err().map(ToString::to_string),
            });
            Ok(())
        });
        result.and(recorded)
    }
    pub fn frame(&self, at: Instant, packet: Option<VisualPacket>) -> io::Result<()> {
        self.with(|log| {
            log.check(log.frames.len())?;
            log.frames.push((log.us(at), packet));
            Ok(())
        })
    }
    pub fn event(&self, event: TargetEvent) -> io::Result<()> {
        self.with(|log| {
            log.check(log.events.len())?;
            log.events.push((log.us(event.arrived_at), event.payload));
            Ok(())
        })
    }
    pub fn scope(
        &self,
        kind: &'static str,
        start: Instant,
        trajectory: Option<([f64; 2], [f64; 2], u64)>,
    ) -> io::Result<Scope> {
        let mut id = None;
        self.with(|log| {
            log.check(log.windows.len())?;
            id = Some(log.windows.len());
            log.windows.push(Window {
                kind,
                start: log.us(start),
                end: None,
                trajectory,
            });
            Ok(())
        })?;
        Ok(Scope {
            log: self.clone(),
            id,
        })
    }
    pub fn write_json(&self, out: &mut String) -> io::Result<()> {
        if self.0.is_none() {
            out.push_str("null");
            return Ok(());
        }
        self.with(|log| {
            let _ = write!(out, "{{\"clock\":\"host_monotonic_us\",\"end_us\":{},\"complete\":{},\"limit_per_stream\":{},\"capture_offset_us\":{}",
                log.us(Instant::now()), !log.overflowed, LIMIT,
                log.capture_offset_us.map_or("null".into(), |v| v.to_string()));
            out.push_str(",\"input_columns\":[\"start_us\",\"end_us\",\"kind\",\"arguments\",\"error\"],\"inputs\":[");
            for (i,s) in log.inputs.iter().enumerate() {
                if i>0 { out.push(','); }
                let _ = write!(out,"[{},{},",s.start,s.end);
                match s.input {
                    Input::Key(code,pressed) => { let _ = write!(out,"\"key\",[{},{}]",code,pressed); }
                    Input::Move{u,x,y} => { let _ = write!(out,"\"abs\",[{u},{x},{y}]"); }
                    Input::Reset => out.push_str("\"reset\",[]"),
                }
                out.push(',');
                match &s.error { Some(e) => write_string(out,e), None=>out.push_str("null") }
                out.push(']');
            }
            out.push_str("],\"frame_columns\":[\"t_us\",\"packet\"],\"packet_columns\":[\"has_pointer\",\"health_counter\",\"frame_seq\",\"move_seq\",\"x\",\"y\",\"key_seq\",\"key_ring\"],\"frames\":[");
            for (i,(t,packet)) in log.frames.iter().enumerate() {
                if i>0 {out.push(',');} let _=write!(out,"[{t},");
                if let Some(p)=packet {
                    let _=write!(out,"[{},{},{},{},{},{},{},[",p.has_pointer,p.health_counter.map_or("null".into(),|v|v.to_string()),p.frame_seq,p.move_seq,p.cursor_x,p.cursor_y,p.key_seq);
                    for (j,k) in p.ring.iter().enumerate() { if j>0 {out.push(',');} let _=write!(out,"[{},{}]",k.code,k.pressed); }
                    out.push_str("]]");
                } else {out.push_str("null");}
                out.push(']');
            }
            out.push_str("],\"event_columns\":[\"t_us\",\"kind\",\"arguments\"],\"events\":[");
            for (i,(t,p)) in log.events.iter().enumerate() {
                if i>0 {out.push(',');}
                match p {
                    crate::hid::TargetPayload::Abs([x,y])=>{let _=write!(out,"[{t},\"abs\",[{x},{y}]]");}
                    crate::hid::TargetPayload::Key(k,v)=>{let _=write!(out,"[{t},\"key\",[{},{}]]",k.0,v);}
                }
            }
            out.push_str("],\"windows\":[");
            for (i,w) in log.windows.iter().enumerate() {
                if i>0 {out.push(',');} let _=write!(out,"{{\"id\":{i},\"kind\":\"{}\",\"start_us\":{},\"end_us\":{}",w.kind,w.start,w.end.map_or("null".into(),|v|v.to_string()));
                if let Some((p0,p1,duration))=w.trajectory {let _=write!(out,",\"trajectory\":{{\"units\":\"target_abs4095\",\"p0\":[{},{}],\"p1\":[{},{}],\"duration_us\":{duration}}}",p0[0],p0[1],p1[0],p1[1]);}
                out.push('}');
            }
            out.push_str("]}"); Ok(())
        })
    }
}

pub fn write_string(out: &mut String, value: &str) {
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn frames_events_and_capture_offset_share_one_clock() {
        let log = RawLog::new(true);
        let origin = Instant::now();
        log.0.as_ref().unwrap().lock().unwrap().origin = origin;
        let capture_start = origin + std::time::Duration::from_micros(100);
        let arrival = origin + std::time::Duration::from_micros(1234);
        log.capture_started(capture_start).unwrap();
        log.frame(arrival, None).unwrap();
        log.event(TargetEvent {
            arrived_at: arrival,
            payload: crate::hid::TargetPayload::Abs([1.0, 2.0]),
        })
        .unwrap();
        let data = log.0.as_ref().unwrap().lock().unwrap();
        assert_eq!(data.capture_offset_us, Some(100));
        assert_eq!(data.frames[0].0, 1234);
        assert_eq!(data.events[0].0, 1234);
    }

    #[test]
    fn preserves_duplicates_failed_submissions_and_scope_closure() {
        let log = RawLog::new(true);
        let now = Instant::now();
        log.frame(now, None).unwrap();
        log.frame(now, None).unwrap();
        {
            let scope = log.scope("key_trial", now, None).unwrap();
            assert_eq!(scope.id, Some(0));
        }
        assert!(
            log.submit(Input::Key(30, true), || Err(io::Error::other(
                "uncertain \"delivery\"\n"
            )))
            .is_err()
        );
        let mut out = String::new();
        log.write_json(&mut out).unwrap();
        assert!(out.contains("uncertain \\\"delivery\\\"\\u000a"));
        let guard = log.0.as_ref().unwrap().lock().unwrap();
        assert_eq!(guard.frames.len(), 2);
        assert!(guard.windows[0].end.is_some());
        assert!(guard.inputs[0].error.is_some());
    }
    #[test]
    fn limit_fails_instead_of_silently_truncating() {
        let log = RawLog::new(true);
        log.0.as_ref().unwrap().lock().unwrap().overflowed = true;
        assert!(log.frame(Instant::now(), None).is_err());
        let mut out = String::new();
        log.write_json(&mut out).unwrap();
        assert!(out.contains("\"complete\":false"));
    }
}
