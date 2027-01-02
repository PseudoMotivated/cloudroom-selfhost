const AGY_LEVEL_ORDER: &[&str] = &["none", "low", "medium", "high", "xhigh", "max"];

fn strip_effort_suffix_from_label(label: &str) -> String {
    let trimmed = label.trim();
    if let Some(open) = trimmed.rfind(" (")
        && trimmed.ends_with(')')
    {
        let inner = trimmed[open + 2..trimmed.len() - 1].to_ascii_lowercase();
        if matches!(
            inner.as_str(),
            "none" | "low" | "medium" | "high" | "xhigh" | "extra" | "extra high" | "max"
        ) {
            return trimmed[..open].trim().to_owned();
        }
    }
    trimmed.to_owned()
}

pub(super) fn parse(output: &str) -> Option<String> {
    let mut raw_rows: Vec<(String, String)> = Vec::new();
    for raw_line in output.lines() {
        let line = raw_line.rsplit('\r').next().unwrap_or(raw_line).trim();
        let Some((id_raw, label_raw)) = line.split_once('\t') else {
            continue;
        };
        let id = id_raw.trim();
        let label = label_raw.trim();
        if id.is_empty() || label.is_empty() || id.contains(char::is_whitespace) {
            continue;
        }
        raw_rows.push((id.to_owned(), label.to_owned()));
    }
    if raw_rows.is_empty() {
        return None;
    }

    let mut families: Vec<(String, String, Vec<String>)> = Vec::new();
    for (id, label) in &raw_rows {
        let (family, level) = id
            .rsplit_once('-')
            .filter(|(_, lvl)| AGY_LEVEL_ORDER.contains(lvl))
            .map_or((id.as_str(), "none"), |(base, lvl)| {
                let grouped = raw_rows.iter().any(|(other, _)| {
                    other != id
                        && other
                            .rsplit_once('-')
                            .is_some_and(|(name, l)| name == base && AGY_LEVEL_ORDER.contains(&l))
                });
                (if grouped { base } else { id.as_str() }, lvl)
            });

        if let Some((_, _, levels)) = families.iter_mut().find(|(f, _, _)| f == family) {
            if !levels.iter().any(|l| l == level) {
                levels.push(level.to_owned());
            }
        } else {
            let clean_label = if level == "none" {
                label.clone()
            } else {
                strip_effort_suffix_from_label(label)
            };
            families.push((family.to_owned(), clean_label, vec![level.to_owned()]));
        }
    }

    let mut lines = Vec::with_capacity(families.len());
    for (family, display_name, mut levels) in families {
        levels.sort_by_key(|l| {
            AGY_LEVEL_ORDER
                .iter()
                .position(|k| *k == l.as_str())
                .unwrap_or(usize::MAX)
        });
        let selected = if levels.iter().any(|l| l == "high") {
            "high".to_owned()
        } else {
            levels.first().cloned().unwrap_or_else(|| "none".to_owned())
        };
        lines.push(format!(
            "{family}\t{display_name}\t{}\t{selected}",
            levels.join(",")
        ));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}
