//! Lenient argument parsing. MCP clients (Claude Desktop in particular) may
//! send numbers/booleans/arrays as strings, so every getter accepts both.

use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value};
use wm_core::{Point, Rect};

pub struct Args<'a>(pub &'a Map<String, Value>);

fn parse_jsonish(s: &str) -> Option<Value> {
    let t = s.trim();
    if t.starts_with('[') || t.starts_with('{') {
        serde_json::from_str(t).ok()
    } else {
        None
    }
}

impl<'a> Args<'a> {
    /// First present, non-null key among `names`.
    pub fn get(&self, names: &[&str]) -> Option<&'a Value> {
        names.iter().find_map(|n| self.0.get(*n).filter(|v| !v.is_null()))
    }

    pub fn str(&self, names: &[&str]) -> Option<String> {
        match self.get(names)? {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            Value::Bool(b) => Some(b.to_string()),
            v => Some(v.to_string()),
        }
    }

    pub fn str_or(&self, names: &[&str], d: &str) -> String {
        self.str(names).filter(|s| !s.trim().is_empty()).unwrap_or_else(|| d.to_string())
    }

    pub fn req_str(&self, names: &[&str]) -> Result<String> {
        self.str(names).ok_or_else(|| anyhow!("{} is required", names[0]))
    }

    /// Loose bool: true/false, "true"/"false"/"1"/"0"/"yes"/"no".
    pub fn bool(&self, names: &[&str], d: bool) -> Result<bool> {
        match self.get(names) {
            None => Ok(d),
            Some(Value::Bool(b)) => Ok(*b),
            Some(Value::Number(n)) => Ok(n.as_f64().unwrap_or(0.0) != 0.0),
            Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" | "on" => Ok(true),
                "false" | "0" | "no" | "off" | "" => Ok(false),
                _ => bail!("{} must be true or false", names[0]),
            },
            Some(_) => bail!("{} must be true or false", names[0]),
        }
    }

    pub fn f64(&self, names: &[&str]) -> Result<Option<f64>> {
        match self.get(names) {
            None => Ok(None),
            Some(Value::Number(n)) => Ok(n.as_f64()),
            Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
            Some(Value::String(s)) => {
                s.trim().parse::<f64>().map(Some).map_err(|_| anyhow!("{} must be a number", names[0]))
            }
            Some(Value::Bool(_)) => bail!("{} must be a number, not a boolean", names[0]),
            Some(_) => bail!("{} must be a number", names[0]),
        }
    }

    pub fn i64(&self, names: &[&str]) -> Result<Option<i64>> {
        Ok(self.f64(names)?.map(|f| f.round() as i64))
    }

    pub fn u32_or(&self, names: &[&str], d: u32) -> Result<u32> {
        match self.i64(names)? {
            None => Ok(d),
            Some(v) if v < 0 => bail!("{} must be >= 0", names[0]),
            Some(v) => Ok(v.min(u32::MAX as i64) as u32),
        }
    }

    fn int_list(&self, names: &[&str]) -> Result<Option<Vec<i64>>> {
        let Some(v) = self.get(names) else { return Ok(None) };
        let owned;
        let v = match v {
            Value::String(s) => {
                if let Some(j) = parse_jsonish(s) {
                    owned = j;
                    &owned
                } else {
                    // "100, 200" or "100 200"
                    let parts: Vec<&str> = s.split([',', ' ']).filter(|p| !p.is_empty()).collect();
                    if parts.is_empty() {
                        return Ok(None);
                    }
                    let mut out = Vec::new();
                    for p in parts {
                        out.push(
                            p.trim().parse::<f64>().map_err(|_| anyhow!("{} must contain integers", names[0]))?.round()
                                as i64,
                        );
                    }
                    return Ok(Some(out));
                }
            }
            v => v,
        };
        match v {
            Value::Array(a) => {
                let mut out = Vec::with_capacity(a.len());
                for x in a {
                    match x {
                        Value::Number(n) => out.push(n.as_f64().unwrap_or(0.0).round() as i64),
                        Value::String(s) => out.push(
                            s.trim().parse::<f64>().map_err(|_| anyhow!("{} must contain integers", names[0]))?.round()
                                as i64,
                        ),
                        Value::Bool(_) => bail!("{} must contain integers, not booleans", names[0]),
                        _ => bail!("{} must contain integers", names[0]),
                    }
                }
                Ok(Some(out))
            }
            Value::Number(n) => Ok(Some(vec![n.as_f64().unwrap_or(0.0).round() as i64])),
            _ => bail!("{} must be a JSON array of integers", names[0]),
        }
    }

    pub fn point(&self, names: &[&str]) -> Result<Option<Point>> {
        match self.int_list(names)? {
            None => Ok(None),
            Some(v) if v.len() == 2 => Ok(Some(Point::new(v[0] as i32, v[1] as i32))),
            Some(_) => bail!("{} must be a list of exactly 2 integers [x, y]", names[0]),
        }
    }

    pub fn rect(&self, names: &[&str]) -> Result<Option<Rect>> {
        match self.int_list(names)? {
            None => Ok(None),
            Some(v) if v.len() == 4 => {
                let r = Rect::new(v[0] as i32, v[1] as i32, v[2] as i32, v[3] as i32);
                if r.is_empty() {
                    bail!("{} must satisfy right > left and bottom > top", names[0]);
                }
                Ok(Some(r))
            }
            Some(_) => bail!("{} must be a JSON array of 4 integers [left, top, right, bottom]", names[0]),
        }
    }

    pub fn ints(&self, names: &[&str]) -> Result<Option<Vec<i64>>> {
        self.int_list(names)
    }

    /// String list: array, JSON string, or comma-separated string.
    pub fn str_list(&self, names: &[&str]) -> Option<Vec<String>> {
        let v = self.get(names)?;
        match v {
            Value::Array(a) => Some(
                a.iter()
                    .map(|x| match x {
                        Value::String(s) => s.clone(),
                        o => o.to_string(),
                    })
                    .collect(),
            ),
            Value::String(s) => {
                if let Some(Value::Array(a)) = parse_jsonish(s) {
                    Some(a.iter().map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string())).collect())
                } else {
                    Some(s.split(',').map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect())
                }
            }
            o => Some(vec![o.to_string()]),
        }
    }

    pub fn array(&self, names: &[&str]) -> Result<Option<Vec<Value>>> {
        match self.get(names) {
            None => Ok(None),
            Some(Value::Array(a)) => Ok(Some(a.clone())),
            Some(Value::String(s)) => match parse_jsonish(s) {
                Some(Value::Array(a)) => Ok(Some(a)),
                _ => bail!("{} must be a JSON array", names[0]),
            },
            Some(_) => bail!("{} must be a JSON array", names[0]),
        }
    }
}
