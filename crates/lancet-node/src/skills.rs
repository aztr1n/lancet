// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 每次查询目录时通过工作目录句柄读取技能元数据。

use lancet_node::read_dir::{HostDir, NulPolicy, ReadError};
use lattice_cxp::SkillEntry;
use yaml_rust2::YamlLoader;

pub fn scan(dirs: &[(HostDir, bool)]) -> Vec<SkillEntry> {
    let mut skills = Vec::new();
    for (dir, enabled) in dirs {
        if *enabled {
            scan_root(dir, ".", &mut skills);
        }
        scan_root(dir, ".agents/skills", &mut skills);
    }
    skills
}

fn scan_root(dir: &HostDir, root: &str, skills: &mut Vec<SkillEntry>) {
    let entries = match dir.entries(root) {
        Ok(Some(entries)) => entries,
        Ok(None) => return,
        Err(reason) => {
            eprintln!(
                "警告：跳过技能目录 {root}（句柄 `{}`）：{reason}",
                dir.name()
            );
            return;
        }
    };
    for entry in entries.into_iter().filter(|e| e.is_dir) {
        let rel_path = if root == "." {
            format!("{}/SKILL.md", entry.name)
        } else {
            format!("{root}/{}/SKILL.md", entry.name)
        };
        match dir
            .read(&rel_path, NulPolicy::Allow)
            .map_err(ReadError::into_message)
            .and_then(|text| text.map(|s| description(&s, &entry.name)).transpose())
        {
            Ok(Some(description)) => skills.push(SkillEntry {
                name: entry.name,
                description,
                handle: dir.name().to_owned(),
                path: rel_path,
            }),
            Ok(None) => {}
            Err(reason) => eprintln!(
                "警告：跳过技能 {rel_path}（句柄 `{}`）：{reason}",
                dir.name()
            ),
        }
    }
}

fn description(text: &str, folder: &str) -> Result<String, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.split_inclusive('\n');
    let delimiter = |line: &str| matches!(line, "---\n" | "---\r\n" | "---");
    let start = lines
        .next()
        .filter(|line| delimiter(line))
        .ok_or("缺少 frontmatter 起始行")?
        .len();
    let mut end = start;
    for line in lines {
        if delimiter(line) {
            break;
        }
        end += line.len();
    }
    if end == text.len() {
        return Err("缺少 frontmatter 闭合行".into());
    }
    let docs =
        YamlLoader::load_from_str(&text[start..end]).map_err(|e| format!("YAML 解析失败：{e}"))?;
    let [doc] = docs.as_slice() else {
        return Err("需要单个 YAML 文档".into());
    };
    if !doc.is_hash() {
        return Err("frontmatter 必须是 YAML 映射".into());
    }
    let name = doc["name"].as_str().ok_or("name 必须是字符串")?;
    if !(1..=64).contains(&name.len())
        || !name
            .bytes()
            .all(|b| matches!(b,b'a'..=b'z'|b'0'..=b'9'|b'-'))
    {
        return Err("name 须由 1 至 64 个小写字母、数字或连字符组成".into());
    }
    if name != folder {
        return Err("name 与所在目录名不一致".into());
    }
    let description = doc["description"]
        .as_str()
        .ok_or("description 必须是字符串")?;
    if description.trim().is_empty() || description.chars().count() > 1024 {
        return Err("description 必须非空且至多 1024 个字符".into());
    }
    Ok(description.to_owned())
}
