//! Static pinyin lookup data: covers the readings of all common characters in the CJK Unified
//! Ideographs basic block (U+4E00..=U+9FFF).
//!
//! Uses a compact binary layout of "deduplicated syllable table + per-code-point u16 main index +
//! sorted polyphone extra table",
//! embedded statically at compile time via `include_bytes!`; at runtime the main reading is O(1) by
//! code point and polyphone readings are O(log N),
//! with zero external dependencies and zero runtime heap allocation. See `pinyin_data/README.md`
//! for the data source and offline generator script.
//!
//! @author kongweiguang

/// First code point (inclusive) of the CJK Unified Ideographs basic block.
const CJK_BASE: u32 = 0x4E00;

/// Last code point (inclusive) of the CJK Unified Ideographs basic block.
const CJK_END: u32 = 0x9FFF;

/// Total slots covered by the code point table (20992 code points).
const CJK_LEN: usize = (CJK_END - CJK_BASE + 1) as usize;

/// Maximum readings returned for one character (1 most common reading + up to 3 polyphone
/// alternatives).
pub(crate) const MAX_READINGS_PER_CHAR: usize = 4;

/// Main reading index table: 2 bytes per code point (little-endian u16); 0 means no reading,
/// non-zero is the `SYLLABLES` index plus 1.
const PRIMARY_INDEX: &[u8] = include_bytes!("pinyin_data/pinyin_index.bin");

/// Polyphone extra reading table: 4 bytes per record (little-endian `(offset: u16, syllable_idx:
/// u16)`), sorted ascending by `offset`.
const EXTRA_RECORDS: &[u8] = include_bytes!("pinyin_data/pinyin_extra.bin");

/// Byte width of a single polyphone extra record.
const EXTRA_RECORD_BYTES: usize = 4;

/// Deduplicated, lexicographically sorted table of toneless lowercase pinyin syllables (419
/// entries).
const SYLLABLES: [&str; 419] = [
    "a", "ai", "an", "ang", "ao", "ba", "bai", "ban", "bang", "bao", "bei", "ben", "beng", "bi",
    "bian", "biao", "bie", "bin", "bing", "bo", "bu", "ca", "cai", "can", "cang", "cao", "ce",
    "cen", "ceng", "cha", "chai", "chan", "chang", "chao", "che", "chen", "cheng", "chi", "chong",
    "chou", "chu", "chua", "chuai", "chuan", "chuang", "chui", "chun", "chuo", "ci", "cong", "cou",
    "cu", "cuan", "cui", "cun", "cuo", "da", "dai", "dan", "dang", "dao", "de", "dei", "den",
    "deng", "di", "dia", "dian", "diao", "die", "ding", "diu", "dong", "dou", "du", "duan", "dui",
    "dun", "duo", "e", "ei", "en", "eng", "er", "fa", "fan", "fang", "fei", "fen", "feng", "fiao",
    "fo", "fou", "fu", "ga", "gai", "gan", "gang", "gao", "ge", "gei", "gen", "geng", "gong",
    "gou", "gu", "gua", "guai", "guan", "guang", "gui", "gun", "guo", "ha", "hai", "han", "hang",
    "hao", "he", "hei", "hen", "heng", "hm", "hng", "hong", "hou", "hu", "hua", "huai", "huan",
    "huang", "hui", "hun", "huo", "ji", "jia", "jian", "jiang", "jiao", "jie", "jin", "jing",
    "jiong", "jiu", "ju", "juan", "jue", "jun", "ka", "kai", "kan", "kang", "kao", "ke", "kei",
    "ken", "keng", "kong", "kou", "ku", "kua", "kuai", "kuan", "kuang", "kui", "kun", "kuo", "la",
    "lai", "lan", "lang", "lao", "le", "lei", "len", "leng", "li", "lia", "lian", "liang", "liao",
    "lie", "lin", "ling", "liu", "lo", "long", "lou", "lu", "luan", "lun", "luo", "lv", "lve", "m",
    "ma", "mai", "man", "mang", "mao", "me", "mei", "men", "meng", "mi", "mian", "miao", "mie",
    "min", "ming", "miu", "mo", "mou", "mu", "n", "na", "nai", "nan", "nang", "nao", "ne", "nei",
    "nen", "neng", "ng", "ni", "nian", "niang", "niao", "nie", "nin", "ning", "niu", "nong", "nou",
    "nu", "nuan", "nun", "nuo", "nv", "nve", "o", "ou", "pa", "pai", "pan", "pang", "pao", "pei",
    "pen", "peng", "pi", "pian", "piao", "pie", "pin", "ping", "po", "pou", "pu", "qi", "qia",
    "qian", "qiang", "qiao", "qie", "qin", "qing", "qiong", "qiu", "qu", "quan", "que", "qun",
    "ran", "rang", "rao", "re", "ren", "reng", "ri", "rong", "rou", "ru", "rua", "ruan", "rui",
    "run", "ruo", "sa", "sai", "san", "sang", "sao", "se", "sen", "seng", "sha", "shai", "shan",
    "shang", "shao", "she", "shei", "shen", "sheng", "shi", "shou", "shu", "shua", "shuai",
    "shuan", "shuang", "shui", "shun", "shuo", "si", "song", "sou", "su", "suan", "sui", "sun",
    "suo", "ta", "tai", "tan", "tang", "tao", "te", "tei", "teng", "ti", "tian", "tiao", "tie",
    "ting", "tong", "tou", "tu", "tuan", "tui", "tun", "tuo", "wa", "wai", "wan", "wang", "wei",
    "wen", "weng", "wo", "wu", "xi", "xia", "xian", "xiang", "xiao", "xie", "xin", "xing", "xiong",
    "xiu", "xu", "xuan", "xue", "xun", "ya", "yan", "yang", "yao", "ye", "yi", "yin", "ying", "yo",
    "yong", "you", "yu", "yuan", "yue", "yun", "za", "zai", "zan", "zang", "zao", "ze", "zei",
    "zen", "zeng", "zha", "zhai", "zhan", "zhang", "zhao", "zhe", "zhei", "zhen", "zheng", "zhi",
    "zhong", "zhou", "zhu", "zhua", "zhuai", "zhuan", "zhuang", "zhui", "zhun", "zhuo", "zi",
    "zong", "zou", "zu", "zuan", "zui", "zun", "zuo",
];

/// Looks up the most common toneless lowercase pinyin of a character by Unicode code point in O(1).
///
/// Design: computes the offset directly as `cp - 0x4E00` into the main index, avoiding a hash table
/// or runtime initialization.
/// Constraint: only covers characters in `U+4E00..=U+9FFF` that have a reading in the table;
/// out-of-range or index 0 returns `None`.
/// Trade-off: this interface returns only the main reading for polyphones, so `to_pinyin_full` /
/// `to_pinyin_initials` output is unique and deterministic.
pub(crate) fn lookup(ch: char) -> Option<&'static str> {
    let offset = cjk_offset(ch)?;
    let idx = read_u16_le(PRIMARY_INDEX, usize::from(offset) * 2)?;
    syllable_by_index(idx)
}

/// Looks up all available readings of a character (main reading first, then polyphone
/// alternatives).
///
/// Design: in app search, users often type the phrase reading (e.g. "音乐" as `yinyue`, "重庆" as
/// `chongqing`),
/// which the main reading alone would miss; this returns a fixed-length array plus valid length,
/// avoiding heap allocation.
/// Constraint: non-Chinese characters or characters without a reading return `(_, 0)`; at most
/// `MAX_READINGS_PER_CHAR` deduplicated readings per character.
/// Trade-off: binary search over the sorted extra table buys a tiny binary size (only 25 KiB) at
/// O(log N) lookup cost.
pub(crate) fn lookup_all(ch: char) -> ([&'static str; MAX_READINGS_PER_CHAR], usize) {
    let mut out = [""; MAX_READINGS_PER_CHAR];
    let Some(offset) = cjk_offset(ch) else {
        return (out, 0);
    };
    let Some(primary_idx) = read_u16_le(PRIMARY_INDEX, usize::from(offset) * 2) else {
        return (out, 0);
    };
    let Some(primary) = syllable_by_index(primary_idx) else {
        return (out, 0);
    };

    out[0] = primary;
    let mut count = 1usize;

    let record_count = EXTRA_RECORDS.len() / EXTRA_RECORD_BYTES;
    let mut cursor = first_extra_record_index(offset, record_count);
    while cursor < record_count && count < MAX_READINGS_PER_CHAR {
        let base = cursor * EXTRA_RECORD_BYTES;
        let Some(rec_offset) = read_u16_le(EXTRA_RECORDS, base) else {
            break;
        };
        if rec_offset != offset {
            break;
        }
        if let Some(syl_idx) = read_u16_le(EXTRA_RECORDS, base + 2)
            && let Some(syl) = syllable_by_index(syl_idx)
        {
            out[count] = syl;
            count += 1;
        }
        cursor += 1;
    }

    (out, count)
}

/// Computes a character's relative offset within the CJK basic block (U+4E00..=U+9FFF).
///
/// Design: centralizes code point range clipping, so later table offsets always fall within `u16`
/// and `CJK_LEN`.
/// Constraint: characters outside the block return `None`.
fn cjk_offset(ch: char) -> Option<u16> {
    let cp = u32::from(ch);
    let offset = cp.checked_sub(CJK_BASE)?;
    let offset_usize = usize::try_from(offset).ok()?;
    if offset_usize >= CJK_LEN {
        return None;
    }
    u16::try_from(offset_usize).ok()
}

/// Safely reads a little-endian `u16` at the given offset of a byte slice.
///
/// Design: wraps bounds checking and byte-order decoding, eliminating out-of-bounds panics and
/// `unsafe` pointer casts.
/// Constraint: returns `None` when fewer than 2 bytes remain.
fn read_u16_le(bytes: &[u8], byte_offset: usize) -> Option<u16> {
    let slice = bytes.get(byte_offset..byte_offset + 2)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

/// Maps a 1-based syllable index back to the static syllable slice.
///
/// Design: uses 0 as the "no reading" sentinel, avoiding a separate bitmap for missing slots.
/// Constraint: index 0 or out of range returns `None`.
fn syllable_by_index(index: u16) -> Option<&'static str> {
    let pos = usize::from(index).checked_sub(1)?;
    SYLLABLES.get(pos).copied()
}

/// In the polyphone extra table sorted by `offset`, binary-searches the index of the first record
/// with `rec_offset >= target_offset`.
///
/// Design: the extra table only stores the few characters with multiple readings, so a direct
/// binary search avoids a secondary offset index for all 20992 characters.
/// Constraint: `EXTRA_RECORDS` must be sorted non-decreasing by the little-endian `offset` in its
/// first 2 bytes.
fn first_extra_record_index(target_offset: u16, record_count: usize) -> usize {
    let mut lo = 0usize;
    let mut hi = record_count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let rec_offset = read_u16_le(EXTRA_RECORDS, mid * EXTRA_RECORD_BYTES).unwrap_or(u16::MAX);
        if rec_offset < target_offset {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}
