//! Translate the portable question set to the Decisions / System One protocol.
//! Never turn missing evidence or malformed answers into false judgements.
use super::*;
use models::inference;
use rig_core::error::ProviderError;

pub(super) fn validate(req: &Value) -> Result<Vec<&str>> {
    let questions = req["questions"]
        .as_object()
        .filter(|q| !q.is_empty())
        .ok_or_else(|| invalid("Expected named questions"))?;
    let mut needs = Set::new();
    for (id, q) in questions {
        check_text(id, 256, "Question ID")?;
        let kind = q["type"].as_str().unwrap_or("");
        if !matches!(
            &q["instructions"],
            Value::String(_) | Value::Object(_) | Value::Array(_)
        ) {
            return Err(invalid("Missing instructions"));
        }
        let criteria = &q["criteria"];
        match kind {
            "binary"
                if criteria.is_null()
                    || criteria.as_object().is_some_and(|m| {
                        m.keys().all(|k| matches!(k.as_str(), "true" | "false"))
                    }) => {}
            "choice" if criteria.as_object().is_some_and(|m| m.len() >= 2) => {}
            "score" if criteria.as_array().is_some_and(|v| v.len() >= 2) => {}
            "box" if criteria.is_null() => {
                needs.insert("image");
            }
            _ => return Err(invalid(format!("Invalid type or criteria for {id}"))),
        }
        needs.insert(kind);
    }
    if req["state"].is_null() {
        return Err(invalid("Missing decision state"));
    }
    if let Some(parts) = req["state"].as_array() {
        for v in parts {
            if v["type"] == "image" || v["type"] == "image_url" {
                needs.insert("image");
            }
        }
    }
    if needs.contains("box")
        && !req["state"].as_array().is_some_and(|parts| {
            parts
                .iter()
                .any(|part| matches!(part["type"].as_str(), Some("image" | "image_url")))
        })
    {
        return Err(invalid("A box question requires an image in state"));
    }
    Ok(needs.into_iter().collect())
}

pub(super) fn images(t: &mut Tree, req: &mut Value) -> Result<()> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let Some(parts) = req["state"].as_array_mut() else {
        return Ok(());
    };
    let mut budget = 6 << 20;
    for part in parts {
        if part["type"] == "image_url" {
            return Err(invalid("Use a pinned ting image resource"));
        }
        if part["type"] != "image" {
            continue;
        }
        let path = t.resolve(
            part["resource"]
                .as_str()
                .ok_or_else(|| invalid("Expected an image resource"))?,
        )?;
        let node = t.node(&path)?;
        if node.content_rev.is_none() || node.content_rev != part["revision"].as_i64() {
            return Err(invalid("Expected the current image content revision"));
        }
        let size = node.file.as_ref().ok_or_else(missing)?.size;
        if size > budget {
            return Err(invalid("Decision images exceed 6 MiB"));
        }
        budget -= size;
        t.reserve_read(&path, size, ReadMode::Whole)?;
        let bytes = t.file(&node)?.read(&t.blob_dir())?;
        let mime = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            "image/png"
        } else if bytes.starts_with(b"\xff\xd8\xff") {
            "image/jpeg"
        } else {
            return Err(invalid("Expected PNG or JPEG image"));
        };
        *part = json!({"type":"image_url","image_url":{"url":format!("data:{mime};base64,{}",STANDARD.encode(bytes))}});
    }
    Ok(())
}

pub(in crate::tree) const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);

pub(in crate::tree) fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|_| unavailable())
}

pub(in crate::tree) async fn send(
    client: &reqwest::Client,
    route: &models::Route,
    req: &Value,
    retries: u32,
) -> inference::Reply<Value> {
    let path = match route.protocol.as_str() {
        "decisions" => "decisions",
        "systemone" => "systemone",
        _ => return Err(invalid("Expected a Decision route").into()),
    };
    let mut questions = req["questions"].clone();
    for q in questions
        .as_object_mut()
        .ok_or_else(unavailable)?
        .values_mut()
    {
        if q["type"] == "binary" {
            q["type"] = json!("noul");
        }
    }
    let mut post = client
        .post(format!("{}/{path}", route.base_url))
        .json(&json!({"model":route.model,"questions":questions,"state":req["state"]}));
    if let Some(key) = &route.key {
        post = post.bearer_auth(key);
    }
    let transport = |err| {
        inference::classify(
            ProviderError::Http(Arc::new(rig_reqwest::from_reqwest(err))),
            retries,
        )
    };
    let mut r = post.send().await.map_err(transport)?;
    let status = r.status();
    let mut bytes = vec![];
    while let Some(chunk) = r.chunk().await.map_err(transport)? {
        if bytes.len() + chunk.len() > 2 << 20 {
            if !status.is_success() {
                break;
            }
            return Err(invalid("Decision response exceeds 2 MiB").into());
        }
        bytes.extend_from_slice(&chunk);
    }
    if status == reqwest::StatusCode::BAD_REQUEST {
        // Identify LunaRoute's input limit without echoing provider data or prompts.
        if let Ok(raw) = serde_json::from_slice::<Value>(&bytes)
            && raw["error"]["code"] == "systemone_invalid_request"
            && raw["error"]["message"]
                .as_str()
                .is_some_and(|s| s.contains("max_input_tokens"))
        {
            return Err(invalid(
                "Decision model input token limit exceeded. Select a shorter excerpt or use a role with a larger context.",
            ).into());
        }
    }
    if !status.is_success() {
        let failure = rig_core::ProviderResponseError::new(status, String::from_utf8_lossy(&bytes))
            .with_headers(Some(r.headers().clone()));
        return Err(inference::classify(
            ProviderError::ProviderResponse(failure),
            retries,
        ));
    }
    let raw: Value =
        serde_json::from_slice(&bytes).map_err(|_| invalid("Expected a decision response"))?;
    Ok(decode(req, &raw)?)
}

fn malformed() -> Error {
    invalid("Malformed or incomplete decision response")
}
fn probability(v: &Value) -> Result<f64> {
    v.as_f64()
        .filter(|p| (0.0..=1.0).contains(p))
        .ok_or_else(malformed)
}

fn decode(req: &Value, raw: &Value) -> Result {
    let questions = req["questions"].as_object().ok_or_else(malformed)?;
    let answers = raw["answers"]
        .as_object()
        .filter(|m| m.len() == questions.len())
        .ok_or_else(malformed)?;
    let mut out = json!({});
    for (id, q) in questions {
        let a = answers.get(id).ok_or_else(malformed)?;
        let k = q["type"].as_str().ok_or_else(malformed)?;
        if a["type"] != if k == "binary" { "noul" } else { k } {
            return Err(malformed());
        }
        if k == "binary" {
            out[id] = json!({"type":k,"probability":probability(&a["noul"])?});
            continue;
        }
        let confidence = probability(&a["confidence"])?;
        if k == "box" {
            let b = &a["box"];
            if probability(&b["left"])? > probability(&b["right"])?
                || probability(&b["top"])? > probability(&b["bottom"])?
            {
                return Err(malformed());
            }
            out[id] = json!({"type":k,"box":b,"confidence":confidence});
            continue;
        }
        let dist = &a["probabilities"];
        let criteria = &q["criteria"];
        let mut sum = 0.;
        let n = if k == "choice" {
            let keys = criteria.as_object().ok_or_else(malformed)?;
            if !a["choice"].as_str().is_some_and(|s| keys.contains_key(s)) {
                return Err(malformed());
            }
            for key in keys.keys() {
                sum += probability(&dist[key])?;
            }
            out[id] =
                json!({"type":k,"choice":a["choice"],"probabilities":dist,"confidence":confidence});
            keys.len()
        } else {
            let levels = criteria.as_array().ok_or_else(malformed)?;
            let mut probs = vec![];
            let mut position = 0.;
            for (i, level) in levels.iter().enumerate() {
                let item = |arr: &Value| {
                    if arr.is_array() {
                        arr[i].clone()
                    } else {
                        arr[i.to_string()].clone()
                    }
                };
                let p = probability(&item(dist))?;
                if !a["legend"].is_null() && &item(&a["legend"]) != level {
                    return Err(malformed());
                }
                position += i as f64 * p;
                sum += p;
                probs.push(p);
            }
            let score = a["score"].as_f64().ok_or_else(malformed)?;
            if !(0.0..=(levels.len() - 1) as f64).contains(&score)
                || (position - score).abs() > 0.001 * levels.len() as f64
            {
                return Err(malformed());
            }
            out[id] = json!({"type":k,"score":score,"legend":levels,"probabilities":probs,"confidence":confidence});
            levels.len()
        };
        if (sum - 1.).abs() > 0.001
            || dist
                .as_array()
                .map(Vec::len)
                .or_else(|| dist.as_object().map(|m| m.len()))
                != Some(n)
        {
            return Err(malformed());
        }
    }
    Ok(json!({"answers":out,"usage":raw["usage"],"resolved_model":raw["model"]}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn typed_batch_preserves_uncertainty() {
        let req = json!({"questions":{"a":{"type":"binary"},"b":{"type":"choice","criteria":{"A":"one","B":"two"}},"c":{"type":"score","criteria":["low","high"]}}});
        let mut raw = json!({"answers":{"a":{"type":"noul","noul":0.51},"b":{"type":"choice","choice":"A","probabilities":{"A":0.51,"B":0.49},"confidence":0.1},"c":{"type":"score","score":0.1,"probabilities":{"0":0.9,"1":0.1},"confidence":0.9}}});
        let out = decode(&req, &raw).unwrap();
        assert_eq!(out["answers"]["a"]["probability"], 0.51);
        assert_eq!(out["answers"]["c"]["probabilities"], json!([0.9, 0.1]));
        raw["answers"]["b"]["probabilities"]["A"] = json!(0.9);
        assert!(decode(&req, &raw).is_err());
        raw["answers"]["b"] = Value::Null;
        assert!(decode(&req, &raw).is_err());
    }
}
