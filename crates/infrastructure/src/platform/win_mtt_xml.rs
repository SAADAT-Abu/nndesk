//! MttVDD `vdd_settings.xml` 纯文本校验与补丁转换（不执行文件 I/O）。
//!
//! 设计约束：
//! - 仅替换唯一的 `vdd_settings/monitors/count` 数值，保留模板注释、缩进、换行、GPU/EDID 与其它配置；
//! - 始终把 `1920x1080@60Hz` 置于 `<resolutions>` 首位并清除后续重复默认项；
//! - 客户端请求的自定义模式不在既有模板中时，按原模板缩进/换行最小化插入；
//! - 所有转换输入与输出均限制在 1 MiB 内，畸形/重复结构节点显式拒绝。
//!
//! @author kongweiguang

use roxmltree::{Document, Node};

use crate::{error::InfraError, platform::win_idd_mtt::MTT_VDD_DEFAULT_RESOLUTION};

/// 受支持 MttVDD 配置文件的最大字节数（1 MiB），拒绝异常膨胀或恶意文件。
pub const MTT_VDD_MAX_XML_BYTES: u64 = 1024 * 1024;

/// MttVDD 事务恢复日志（JSON 内嵌旧 XML 原文）的独立上限：2 倍 XML 上限 + 64 KiB 元数据余量。
pub const MTT_VDD_RECOVERY_MAX_BYTES: u64 = 2 * MTT_VDD_MAX_XML_BYTES + 64 * 1024;
/// 剥离 UTF-8 BOM 并返回解析输入与原始字符串中的字节偏移。
fn split_bom(xml: &str) -> (&str, usize) {
    match xml.strip_prefix('\u{feff}') {
        Some(rest) => (rest, '\u{feff}'.len_utf8()),
        None => (xml, 0),
    }
}

/// 解析 XML 文档并把解析错误转换为统一配置损坏错误。
fn invalid_xml(reason: impl Into<String>) -> InfraError {
    InfraError::invalid_input("vdd_settings_xml", reason)
}

/// 检查元素是否为指定本地名（忽略 XML 命名空间前缀差异，MttVDD 无命名空间）。
fn element_named<'a, 'input>(node: Node<'a, 'input>, name: &str) -> bool {
    node.is_element() && node.tag_name().name() == name
}

/// 校验解析后的 XML 大小不超过 XML 上限。
pub(super) fn ensure_xml_within_limit(xml: &str) -> Result<(), InfraError> {
    if xml.len() as u64 > MTT_VDD_MAX_XML_BYTES {
        return Err(invalid_xml(format!(
            "vdd_settings.xml exceeds the 1 MiB limit ({} bytes)",
            xml.len()
        )));
    }
    Ok(())
}

/// 查找唯一的 `vdd_settings/monitors/count` 文本节点，返回原始文本范围与该文本切片。
fn locate_unique_count_text<'a>(
    doc: &'a Document<'a>,
    parse_input: &'a str,
) -> Result<(std::ops::Range<usize>, &'a str), InfraError> {
    let root = doc.root_element();
    if root.tag_name().name() != "vdd_settings" {
        return Err(invalid_xml("The root node must be <vdd_settings>"));
    }
    let monitor_nodes: Vec<Node<'a, 'a>> = root
        .children()
        .filter(|node| element_named(*node, "monitors"))
        .collect();
    if monitor_nodes.len() != 1 {
        return Err(invalid_xml(format!(
            "<vdd_settings> must contain exactly one <monitors> (actual {})",
            monitor_nodes.len()
        )));
    }
    let counts: Vec<Node<'a, 'a>> = monitor_nodes[0]
        .children()
        .filter(|node| element_named(*node, "count"))
        .collect();
    if counts.len() != 1 {
        return Err(invalid_xml(format!(
            "<vdd_settings>/<monitors> must contain exactly one <count> (actual {})",
            counts.len()
        )));
    }
    let count = counts[0];
    if count.children().any(|child| child.is_element()) {
        return Err(invalid_xml("<count> cannot contain child elements"));
    }
    let texts: Vec<Node<'a, 'a>> = count.children().filter(|n| n.is_text()).collect();
    if texts.len() != 1 {
        return Err(invalid_xml("<count> must contain a single text number"));
    }
    let range = texts[0].range();
    let raw = &parse_input[range.clone()];
    let value = raw.trim();
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid_xml(
            "<count> must be a non-negative decimal integer",
        ));
    }
    let parsed = value
        .parse::<u32>()
        .map_err(|_| invalid_xml("<count> value overflowed"))?;
    if parsed > u32::from(u8::MAX) {
        return Err(invalid_xml("<count> value is out of the supported range"));
    }
    Ok((range, raw))
}

/// 从 XML 文本解析当前 `monitors/count`，同时验证 XML 结构与唯一 count 约束。
pub fn parse_mtt_vdd_settings_count(xml: &str) -> Result<u8, InfraError> {
    let (parse_input, _) = split_bom(xml);
    let doc = Document::parse(parse_input).map_err(|err| invalid_xml(err.to_string()))?;
    let (_, raw) = locate_unique_count_text(&doc, parse_input)?;
    raw.trim()
        .parse::<u16>()
        .ok()
        .and_then(|value| u8::try_from(value).ok())
        .ok_or_else(|| invalid_xml("<count> value is out of the supported range"))
}

/// 解析单个 `<resolution>` 三元组 `(width, height, refresh_rate)`；字段缺失或非数字返回 `None`。
fn parse_resolution_node(node: Node<'_, '_>) -> Option<(u32, u32, u16)> {
    let field = |name: &str| -> Option<&str> {
        node.children()
            .find(|child| element_named(*child, name))?
            .children()
            .find(|child| child.is_text())?
            .text()
            .map(str::trim)
    };
    let width = field("width")?.parse::<u32>().ok()?;
    let height = field("height")?.parse::<u32>().ok()?;
    let hz = field("refresh_rate")?.parse::<u16>().ok()?;
    Some((width, height, hz))
}

/// 生成给定模式的分辨率块（按给定缩进与换行风格）。
fn resolution_block(indent: &str, nl: &str, mode: (u32, u32, u16)) -> String {
    let (width, height, hz) = mode;
    format!(
        "{indent}<resolution>{nl}{indent}  <width>{width}</width>{nl}{indent}  <height>{height}</height>{nl}{indent}  <refresh_rate>{hz}</refresh_rate>{nl}{indent}</resolution>"
    )
}

/// 把元素范围扩展为其所在完整行的删除范围 `[line_start, line_end_including_newline)`。
/// 保留行前换行符，确保相邻重复项范围首尾相接但绝不重叠，删除后不会把下一行粘连到上一行。
fn full_line_removal_range(bytes: &[u8], range: std::ops::Range<usize>) -> std::ops::Range<usize> {
    let line_start = bytes[..range.start]
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |idx| idx + 1);
    let start = if bytes[line_start..range.start]
        .iter()
        .all(|&byte| matches!(byte, b' ' | b'\t'))
    {
        line_start
    } else {
        range.start
    };
    let mut end = range.end;
    while end < bytes.len() && matches!(bytes[end], b' ' | b'\t') {
        end += 1;
    }
    if bytes[end..].starts_with(b"\r\n") {
        end += 2;
    } else if bytes[end..].starts_with(b"\n") {
        end += 1;
    }
    start..end
}

/// 应用互不重叠的文本编辑（按起始偏移降序，避免偏移漂移）；重叠范围显式断言拒绝。
fn apply_text_edits(xml: &str, mut edits: Vec<(std::ops::Range<usize>, String)>) -> String {
    edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
    let mut next_end = xml.len();
    for (range, _) in &edits {
        assert!(
            range.start <= range.end && range.end <= next_end,
            "文本编辑范围越界或重叠：{range:?}（下一上界 {next_end}，文档长度 {}）",
            xml.len()
        );
        next_end = range.start;
    }
    let mut result = xml.to_owned();
    for (range, replacement) in edits {
        result.replace_range(range, &replacement);
    }
    result
}

/// 读取指定字节位置所在行的纯空白缩进前缀。
fn line_indent_at(xml: &str, position: usize) -> Option<String> {
    let line_start = xml[..position].rfind('\n').map_or(0, |idx| idx + 1);
    let prefix = &xml[line_start..position];
    (!prefix.is_empty() && prefix.bytes().all(|b| matches!(b, b' ' | b'\t')))
        .then(|| prefix.to_owned())
}

/// 查找唯一的 `<resolutions>` 子元素；超过一个视为畸形配置。
fn unique_resolutions_node<'a, 'input>(
    root: Node<'a, 'input>,
) -> Result<Option<Node<'a, 'input>>, InfraError> {
    let nodes: Vec<Node<'a, 'input>> = root
        .children()
        .filter(|node| element_named(*node, "resolutions"))
        .collect();
    if nodes.len() > 1 {
        return Err(invalid_xml(format!(
            "<vdd_settings> can contain at most one <resolutions> (actual {})",
            nodes.len()
        )));
    }
    Ok(nodes.first().copied())
}

/// 纯转换：确保 `<resolutions>` 首项是 `1920x1080@60Hz`，并清除后续重复的默认分辨率条目。
fn ensure_default_resolution_head_transform(xml: &str) -> Result<String, InfraError> {
    let (parse_input, offset) = split_bom(xml);
    let doc = Document::parse(parse_input).map_err(|err| invalid_xml(err.to_string()))?;
    let root = doc.root_element();
    if root.tag_name().name() != "vdd_settings" {
        return Err(invalid_xml("The root node must be <vdd_settings>"));
    }
    let nl = if xml.contains("\r\n") { "\r\n" } else { "\n" };
    let Some(resolutions) = unique_resolutions_node(root)? else {
        let root_range = root.range();
        let close_rel = parse_input[root_range.clone()]
            .rfind("</")
            .ok_or_else(|| invalid_xml("Cannot locate the </vdd_settings> end tag"))?;
        let close_abs = offset + root_range.start + close_rel;
        let close_line_start = xml[..close_abs].rfind('\n').map_or(0, |idx| idx + 1);
        let close_prefix = &xml[close_line_start..close_abs];
        let close_on_own_line = close_line_start > 0
            && close_prefix
                .bytes()
                .all(|byte| matches!(byte, b' ' | b'\t'));
        let outer_indent = if close_on_own_line { close_prefix } else { "" };
        let child_indent = root
            .children()
            .find(|node| node.is_element())
            .and_then(|node| line_indent_at(xml, offset + node.range().start))
            .unwrap_or_else(|| format!("{outer_indent}  "));
        let resolution_indent = format!("{child_indent}  ");
        let block = resolution_block(&resolution_indent, nl, MTT_VDD_DEFAULT_RESOLUTION);
        let resolutions_block =
            format!("{child_indent}<resolutions>{nl}{block}{nl}{child_indent}</resolutions>");
        let (insert_at, snippet) = if close_on_own_line {
            (close_line_start, format!("{resolutions_block}{nl}"))
        } else {
            (
                close_abs,
                format!("{nl}{resolutions_block}{nl}{outer_indent}"),
            )
        };
        return Ok(apply_text_edits(xml, vec![(insert_at..insert_at, snippet)]));
    };

    let res_range = resolutions.range();
    let res_text = &parse_input[res_range.clone()];
    let open_rel_end = res_text
        .find('>')
        .map(|idx| idx + 1)
        .ok_or_else(|| invalid_xml("The <resolutions> start tag is incomplete"))?;
    let self_closing = res_text[..open_rel_end].trim_end().ends_with("/>");
    if self_closing {
        let outer_indent =
            line_indent_at(xml, offset + res_range.start).unwrap_or_else(|| "  ".to_owned());
        let block_indent = format!("{outer_indent}  ");
        let block = resolution_block(&block_indent, nl, MTT_VDD_DEFAULT_RESOLUTION);
        let replacement = format!("<resolutions>{nl}{block}{nl}{outer_indent}</resolutions>");
        let result = apply_text_edits(
            xml,
            vec![(
                (offset + res_range.start)..(offset + res_range.end),
                replacement,
            )],
        );
        return Ok(result);
    }

    let resolution_nodes: Vec<Node<'_, '_>> = resolutions
        .children()
        .filter(|node| element_named(*node, "resolution"))
        .collect();
    let first_is_default = resolution_nodes
        .first()
        .is_some_and(|node| parse_resolution_node(*node) == Some(MTT_VDD_DEFAULT_RESOLUTION));

    // 收集需要删除的重复默认分辨率整行范围：首位已是默认时保留首项，否则全部移除后统一插到首位。
    let mut removals = Vec::new();
    for (idx, node) in resolution_nodes.iter().enumerate() {
        if parse_resolution_node(*node) != Some(MTT_VDD_DEFAULT_RESOLUTION) {
            continue;
        }
        if first_is_default && idx == 0 {
            continue;
        }
        let raw_range = (offset + node.range().start)..(offset + node.range().end);
        removals.push((
            full_line_removal_range(xml.as_bytes(), raw_range),
            String::new(),
        ));
    }
    let cleaned = if removals.is_empty() {
        xml.to_owned()
    } else {
        apply_text_edits(xml, removals)
    };
    if first_is_default {
        return Ok(cleaned);
    }

    // 首位不是默认：在清理后的文本中把默认块插入到 <resolutions> 开头。
    let (clean_input, clean_offset) = split_bom(&cleaned);
    let clean_doc = Document::parse(clean_input).map_err(|err| invalid_xml(err.to_string()))?;
    let clean_root = clean_doc.root_element();
    let clean_resolutions = unique_resolutions_node(clean_root)?
        .ok_or_else(|| invalid_xml("The <resolutions> node was lost after cleanup"))?;
    let clean_res_range = clean_resolutions.range();
    let clean_res_text = &clean_input[clean_res_range.clone()];
    let clean_open_end = clean_res_text
        .find('>')
        .map(|idx| idx + 1)
        .ok_or_else(|| invalid_xml("The <resolutions> start tag is incomplete"))?;
    let clean_open_abs_end = clean_offset + clean_res_range.start + clean_open_end;
    let clean_nodes: Vec<Node<'_, '_>> = clean_resolutions
        .children()
        .filter(|node| element_named(*node, "resolution"))
        .collect();
    let indent = clean_nodes
        .first()
        .and_then(|node| line_indent_at(&cleaned, clean_offset + node.range().start))
        .unwrap_or_else(|| "    ".to_owned());
    let block = resolution_block(&indent, nl, MTT_VDD_DEFAULT_RESOLUTION);
    let rest = &cleaned[clean_open_abs_end..];
    let (insert_at, insert_text) = if rest.starts_with("\r\n") {
        (clean_open_abs_end + 2, format!("{block}{nl}"))
    } else if rest.starts_with('\n') {
        (clean_open_abs_end + 1, format!("{block}{nl}"))
    } else {
        (clean_open_abs_end, format!("{nl}{block}{nl}"))
    };
    Ok(apply_text_edits(
        &cleaned,
        vec![(insert_at..insert_at, insert_text)],
    ))
}

/// 确保 `<resolutions>` 首项是 `1920x1080@60Hz`，同时保留模板其余内容与格式。
pub fn ensure_mtt_vdd_default_resolution_head(xml: &str) -> Result<String, InfraError> {
    ensure_xml_within_limit(xml)?;
    let result = ensure_default_resolution_head_transform(xml)?;
    ensure_xml_within_limit(&result)?;
    Ok(result)
}

/// 纯转换：若请求的自定义模式不在 `<resolutions>` 中，则在默认首项后按模板缩进/换行最小化插入。
fn merge_requested_resolution_transform(
    xml: &str,
    requested_mode: Option<(u32, u32, u16)>,
) -> Result<String, InfraError> {
    let Some(mode) = requested_mode else {
        return Ok(xml.to_owned());
    };
    if mode == MTT_VDD_DEFAULT_RESOLUTION {
        return Ok(xml.to_owned());
    }
    let (parse_input, offset) = split_bom(xml);
    let doc = Document::parse(parse_input).map_err(|err| invalid_xml(err.to_string()))?;
    let root = doc.root_element();
    if root.tag_name().name() != "vdd_settings" {
        return Err(invalid_xml("The root node must be <vdd_settings>"));
    }
    let Some(resolutions) = unique_resolutions_node(root)? else {
        return Err(invalid_xml(
            "The <resolutions> node is missing before merging custom resolutions",
        ));
    };
    let resolution_nodes: Vec<Node<'_, '_>> = resolutions
        .children()
        .filter(|node| element_named(*node, "resolution"))
        .collect();
    if resolution_nodes
        .iter()
        .any(|node| parse_resolution_node(*node) == Some(mode))
    {
        return Ok(xml.to_owned());
    }
    let nl = if xml.contains("\r\n") { "\r\n" } else { "\n" };
    let indent = resolution_nodes
        .first()
        .and_then(|node| line_indent_at(xml, offset + node.range().start))
        .unwrap_or_else(|| "    ".to_owned());
    let block = resolution_block(&indent, nl, mode);
    let (insert_at, insert_text) = if let Some(first) = resolution_nodes.first() {
        let first_end = offset + first.range().end;
        let after_first = &xml[first_end..];
        if let Some(rel) = after_first.find('\n')
            && after_first[..rel].trim().is_empty()
        {
            (first_end + rel + 1, format!("{block}{nl}"))
        } else {
            let res_range = resolutions.range();
            let res_text = &parse_input[res_range.clone()];
            let close_rel = res_text
                .rfind("</resolutions>")
                .ok_or_else(|| invalid_xml("Cannot locate the </resolutions> end tag"))?;
            let close_abs = offset + res_range.start + close_rel;
            let outer_indent =
                line_indent_at(xml, offset + res_range.start).unwrap_or_else(|| "  ".to_owned());
            (close_abs, format!("{nl}{block}{nl}{outer_indent}"))
        }
    } else {
        let res_range = resolutions.range();
        let res_text = &parse_input[res_range.clone()];
        let open_rel_end = res_text
            .find('>')
            .map(|idx| idx + 1)
            .ok_or_else(|| invalid_xml("The <resolutions> start tag is incomplete"))?;
        (
            offset + res_range.start + open_rel_end,
            format!("{nl}{block}{nl}"),
        )
    };
    Ok(apply_text_edits(
        xml,
        vec![(insert_at..insert_at, insert_text)],
    ))
}

/// 仅修改唯一 `vdd_settings/monitors/count` 数值、把默认分辨率置顶，并按需合并请求的自定义模式。
pub fn patch_mtt_vdd_settings_xml_with_mode(
    xml: &str,
    monitor_count: u8,
    requested_mode: Option<(u32, u32, u16)>,
) -> Result<String, InfraError> {
    ensure_xml_within_limit(xml)?;
    let updated_count = {
        let (parse_input, offset) = split_bom(xml);
        let doc = Document::parse(parse_input).map_err(|err| invalid_xml(err.to_string()))?;
        let (range, raw) = locate_unique_count_text(&doc, parse_input)?;
        let value = raw.trim();
        if value
            .parse::<u32>()
            .map(|v| v > u32::from(u8::MAX))
            .unwrap_or(true)
        {
            return Err(invalid_xml("<count> value is out of the supported range"));
        }
        let leading = raw.len() - raw.trim_start().len();
        let start = offset + range.start + leading;
        let end = start + value.len();
        apply_text_edits(xml, vec![(start..end, monitor_count.to_string())])
    };
    ensure_xml_within_limit(&updated_count)?;
    let with_default_head = ensure_default_resolution_head_transform(&updated_count)?;
    ensure_xml_within_limit(&with_default_head)?;
    let merged = merge_requested_resolution_transform(&with_default_head, requested_mode)?;
    ensure_xml_within_limit(&merged)?;
    Ok(merged)
}

/// 仅修改唯一 `vdd_settings/monitors/count` 数值并把默认分辨率置顶，保留模板注释、缩进与所有其它配置。
pub fn patch_mtt_vdd_settings_xml(xml: &str, monitor_count: u8) -> Result<String, InfraError> {
    patch_mtt_vdd_settings_xml_with_mode(xml, monitor_count, None)
}
