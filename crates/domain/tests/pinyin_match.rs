//! Pinyin matching engine integration tests: covers single-character lookup, full pinyin/initials
//! conversion and multi-candidate fuzzy matching for app search.
//!
//! @author kongweiguang

use nndesk_domain::pinyin::{char_pinyin, matches_app_query, to_pinyin_full, to_pinyin_initials};

/// Test helper that builds a window title list, so each case need not repeat `to_string`.
///
/// Design: keeps test cases focused on matching semantics and reduces boilerplate.
fn titles(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

/// Verifies single-character lookup for common characters, boundary characters and non-Chinese
/// characters.
#[test]
fn char_pinyin_looks_up_common_and_boundary_chars() {
    assert_eq!(char_pinyin('微'), Some("wei"));
    assert_eq!(char_pinyin('信'), Some("xin"));
    assert_eq!(char_pinyin('一'), Some("yi"));
    assert_eq!(char_pinyin('绿'), Some("lv"));
    assert_eq!(char_pinyin('女'), Some("nv"));
    assert_eq!(char_pinyin('a'), None);
    assert_eq!(char_pinyin('1'), None);
    assert_eq!(char_pinyin('，'), None);
    assert_eq!(char_pinyin('😀'), None);
}

/// Verifies concatenated full pinyin: Chinese becomes lowercase toneless main readings, ASCII
/// alphanumerics are lowercased and kept, punctuation and whitespace are dropped.
#[test]
fn full_pinyin_converts_han_and_keeps_ascii_alnum() {
    assert_eq!(to_pinyin_full("微信"), "weixin");
    assert_eq!(to_pinyin_full("钉钉"), "dingding");
    assert_eq!(to_pinyin_full("网易云音乐"), "wangyiyunyinle");
    assert_eq!(to_pinyin_full("QQ音乐 2024!"), "qqyinle2024");
    assert_eq!(to_pinyin_full("Visual Studio Code"), "visualstudiocode");
    assert_eq!(to_pinyin_full(""), "");
}

/// Verifies initials conversion: Chinese uses the initial of the main reading, ASCII alphanumerics
/// are lowercased and kept.
#[test]
fn initials_take_first_letter_of_han() {
    assert_eq!(to_pinyin_initials("微信"), "wx");
    assert_eq!(to_pinyin_initials("钉钉"), "dd");
    assert_eq!(to_pinyin_initials("网易云音乐"), "wyyyl");
    assert_eq!(to_pinyin_initials("QQ音乐"), "qqyl");
    assert_eq!(to_pinyin_initials("飞书 7.0"), "fs70");
}

/// Verifies the static table covers high-frequency characters and has high coverage across
/// U+4E00..=U+9FA5 (far beyond the 3755 GB2312 level-1 characters).
#[test]
fn covers_common_han_and_cjk_basic_block() {
    let sample = "的一是在不了有和人这中大为上个国我以要他时来用们生到作地于出就分对成会可主发年动同工也能下过子说产种面而方后多定行学法所民得经十三之进着等部度家电力里如水化高自二理起小物现实加量都两体制机当使点从业本去把性好应开它合还因由其些然前外天政四日那社义事平形相全表间样与关各重新线内数正心反你明看原又么利比或但质气第向道命此变条只没结解问意建月公无系军很情者最立代想已通并提直题党程展五果料象员革位入常文总次品式活设及管特件长求老头基资边流路级少图山统接知较将组见计别她手角期根论运农指几九区强放决西被干做必战先回则任取据处府研队南给色光门即保治北造百规热领七海口东导器压志世金增争济阶油思术极交受联什认六共权收证改清己美再采转更单风切打白教速花带安场身车例真务具万每目至达走积示议声报斗完类八离华名确才科张信马节话米整空元况今集温传土许步群广石记需段研界拉林律叫且究观越织装影算低持音众书布复容儿须际商非验连断深难近矿千周委素技备半办青省列习响约支般史感劳便团往酸历市克何除消构府称太准精值号率族维划选标写存候毛亲快效斯院查江型眼王按格养易置派层片始却专状育厂京识适属圆包火住调满县局照参红细引听该铁价严龙飞";
    for ch in sample.chars() {
        assert!(char_pinyin(ch).is_some(), "missing pinyin for {ch}");
    }

    let covered = (0x4E00u32..=0x9FA5u32)
        .filter_map(char::from_u32)
        .filter(|&ch| char_pinyin(ch).is_some())
        .count();
    assert!(
        covered >= 20_800,
        "expected full U+4E00..=U+9FA5 coverage, got {covered}"
    );
}

/// Verifies empty and whitespace-only queries match every app.
#[test]
fn empty_or_blank_query_matches_everything() {
    assert!(matches_app_query("", "微信", None, &[]));
    assert!(matches_app_query("   \t\n ", "钉钉", Some("DingTalk"), &[]));
    assert!(matches_app_query("", "", None, &[]));
}

/// Verifies full pinyin, prefix and whitespace-insensitive queries match Chinese app names
/// (including polyphone readings).
#[test]
fn full_pinyin_and_prefix_hit_chinese_name() {
    assert!(matches_app_query("weixin", "微信", None, &[]));
    assert!(matches_app_query("wei", "微信", None, &[]));
    assert!(matches_app_query("WeiXin", "微信", None, &[]));
    assert!(matches_app_query("wei xin", "微信", None, &[]));
    assert!(matches_app_query("dingding", "钉钉", None, &[]));
    assert!(matches_app_query("yinyue", "网易云音乐", None, &[]));
    assert!(matches_app_query("yinle", "网易云音乐", None, &[]));
    assert!(matches_app_query("chongqing", "重庆银行", None, &[]));
    assert!(matches_app_query("yinhang", "重庆银行", None, &[]));
    assert!(matches_app_query("qqyinyue", "QQ 音乐", None, &[]));
}

/// Verifies abbreviated initials match Chinese app names (including polyphone initials).
#[test]
fn initials_hit_chinese_name() {
    assert!(matches_app_query("wx", "微信", None, &[]));
    assert!(matches_app_query("dd", "钉钉", None, &[]));
    assert!(matches_app_query("wyy", "网易云音乐", None, &[]));
    assert!(matches_app_query("WYY", "网易云音乐", None, &[]));
    assert!(matches_app_query("wyyyy", "网易云音乐", None, &[]));
    assert!(matches_app_query("cqyh", "重庆银行", None, &[]));
    assert!(matches_app_query("qqyy", "QQ 音乐", None, &[]));
}

/// Verifies queries containing Chinese only use original-text substring matching, avoiding
/// homophone false matches.
#[test]
fn chinese_query_uses_raw_substring_only() {
    assert!(matches_app_query("微信", "微信", None, &[]));
    assert!(matches_app_query("微", "微信", None, &[]));
    assert!(matches_app_query("云音", "网易云音乐", None, &[]));
    assert!(matches_app_query("音乐", "QQ 音乐", None, &[]));
    assert!(matches_app_query("qq音乐", "QQ 音乐", None, &[]));
    assert!(!matches_app_query("未信", "微信", None, &[]));
}

/// Verifies case-insensitive and whitespace-free matching of English names.
#[test]
fn english_name_is_case_insensitive() {
    assert!(matches_app_query("wechat", "微信", Some("WeChat"), &[]));
    assert!(matches_app_query("WECHAT", "微信", Some("WeChat"), &[]));
    assert!(matches_app_query("TALK", "钉钉", Some("DingTalk"), &[]));
    assert!(matches_app_query(
        "cloud music",
        "网易云音乐",
        Some("NetEase Cloud Music"),
        &[]
    ));
    assert!(matches_app_query("Code", "Visual Studio Code", None, &[]));
}

/// Verifies window title candidates match by original text, English, full pinyin and initials.
#[test]
fn window_title_can_hit() {
    let wins = titles(&["文件传输助手", "Inbox - Outlook"]);
    assert!(matches_app_query("chuanshu", "微信", None, &wins));
    assert!(matches_app_query("wjcs", "微信", None, &wins));
    assert!(matches_app_query("outlook", "邮件", None, &wins));
    assert!(matches_app_query("传输", "微信", None, &wins));
}

/// Verifies unrelated and punctuation-only queries produce no false matches.
#[test]
fn unrelated_query_does_not_match() {
    let wins = titles(&["文件传输助手"]);
    assert!(!matches_app_query("qq", "微信", Some("WeChat"), &wins));
    assert!(!matches_app_query("zz", "钉钉", Some("DingTalk"), &[]));
    assert!(!matches_app_query("飞书", "钉钉", None, &[]));
    assert!(!matches_app_query("!!!", "微信", None, &[]));
    assert!(!matches_app_query("wei!", "微信", None, &[]));
}
