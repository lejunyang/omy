//! slot 区的原地改写：增删改密码，不触碰载荷。
//!
//! # 为什么必须是原地改写
//!
//! 密码变更的正确成本是**毫秒级**（文档 03 §4.3）。用「解密后重新加密」来
//! 代替是错的，且错得不止是慢：
//!
//! - 会换掉 `file_uuid` 与 `base_nonce`，全部密文字节随之改变。对外部观察者
//!   而言这是一个全新文件——增量备份要重传整份，去重失效；
//! - 大文件是数小时的重写，中途失败就可能同时失去新旧两份；
//! - 破坏了「改密码只动头部」这一可验证的性质。
//!
//! 所以本模块只重建 384 字节的 slot 区并重算 32 字节头部 MAC，
//! 载荷密文与 `file_uuid` **逐字节不变**。
//!
//! # 为什么不能只覆写「那一个 slot」
//!
//! 每个 slot 的包裹密钥由 `(KEK, file_uuid, slot_index)` 唯一确定，所以
//! 一个 slot 的密文只在它所在的下标上有效。但**我们无法知道其余 7 个 slot
//! 里哪些是真实的**——这正是可否认性的设计目标（空槽填随机，字节层面不可
//! 区分）。因此：
//!
//! - `add` 无法「找一个空槽填进去」，因为分不清空槽和别人的槽。若猜错就会
//!   静默覆盖掉另一个密码，用户直到下次用那个密码才会发现，那时已无法恢复。
//! - 唯一诚实的做法是：**要求调用方提供本次操作后应当保留的全部密码**，
//!   据此整体重建 slot 区。
//!
//! 这个约束不是实现偷懒，而是格式的直接后果，必须如实反映在 UI 文案里：
//! 「加一个密码」实际语义是「重新声明这个文件的密码集合」。
//!
//! # 但「保住一个槽」不需要先认出它（[`OtherSlots::Carry`]）
//!
//! 上面那段长期被理解成「改密码必然抹掉不认识的槽」，于是出现了一个实测
//! 确认的真缺陷：文件挂着「主密码 + 恢复码」，`key change` 只提供当前与新
//! 密码，恢复码就被当作不认识的槽填成了随机字节。用户改一次密码即永久失去
//! 恢复码，且只会在真正忘记密码那天才发现。
//!
//! 实际上**不知道某个槽属于谁，照样能把它原样搬过去**：
//!
//! ```text
//! 常规重建：        新密码可开 = true，恢复码可开 = false
//! 原样搬运+重算 MAC：新密码可开 = true，恢复码可开 = true，明文正确
//! ```
//!
//! 成立靠三个性质叠加：slot 密文只依赖 `(KEK, file_uuid, slot_index)`、与
//! 相邻槽无关；本模块保留原 FEK，旧槽里包的还是同一个 FEK；头部 MAC 的密钥
//! 同样由 FEK 派生，搬完重算一次即自洽。
//!
//! **「保住某个槽」与「知道某个槽是什么」是两件事，前者不需要后者。**
//!
//! 所以上面那条约束要精确化：调用方仍须提供「本次操作后应当能打开此文件的
//! 密码」，但**不必**穷举文件上原有的全部密码——不提供的那些会被原样保留
//! （`Carry`）或明确作废（`Discard`），由调用方选择。
//!
//! 代价是保留只能**无差别**：想清掉某个特定密码，本模块做不到，只能整体
//! `Discard` 或换 FEK 重新加密。UI 必须讲清这点，否则用户会以为「改了密码
//! 别人就进不来了」。
//!
//! # 与「轮换 FEK」的区别
//!
//! 本模块**不换 FEK**。所以移除一个密码后，如果攻击者留有旧文件副本，他仍
//!能用旧密码打开那个副本——移除只影响这一份文件的未来。真正的密钥轮换必须
//! 重新加密载荷，属于另一个操作。这一点必须对用户讲清楚，否则会给人错误的
//! 安全感。

use crate::asymmetric::PrivateKey;
use crate::crypto::{Kek, ZERO_NONCE, header_mac};
use crate::error::{Error, Result};
use crate::header::{
    FIXED_HEADER_LEN, FixedHeader, HEADER_MAC_LEN, SLOT_AREA_LEN, SLOT_AREA_OFFSET, SLOT_COUNT,
    SLOT_LEN, TLV_AREA_OFFSET,
};
use crate::slotdir::{SlotDirectory, SlotEntry, SlotKind};
use crate::util::Writer;

/// slot 区改写的结果。
#[derive(Debug)]
pub struct RewriteOutcome {
    /// 改写后的字节：传进来的是完整文件，这里就是完整文件；只传了头部，
    /// 这里就只有头部，要用 [`crate::file::replace_header_file`] 写回——
    /// 直接写盘会把文件截断。
    pub bytes: Vec<u8>,
    /// 解开原文件时命中的 slot 下标，供调用方展示。
    pub opened_slot: u16,
    /// 改写后占用的 slot 数量（即传入的 KEK 个数）。
    pub slot_used: usize,
    /// 原样搬运过来的、来历不明的槽数量。
    ///
    /// 这个数字**不代表「还有几个密码」**：它把真实的其它密码和随机填充
    /// 算在了一起，因为两者在字节层面本就不可区分（可否认性）。
    /// 所以 UI 不能拿它说「保留了 N 个密码」——那是它并不知道的事。
    ///
    /// 它唯一的正当用途是端到端验证：断言「搬运策略下这个数是 7，
    /// 清场策略下是 0」，从而证明两条路径真的走了不同实现。
    pub carried_opaque: usize,
    /// 本次操作是否可能顶掉了原先占着这些下标的槽。
    ///
    /// 新钥匙没有腾出来的槽可用时（典型是 `add`），只能写进一个来历不明的
    /// 槽——**而我们无法知道那里原来是真密码还是随机填充**。
    ///
    /// 为 true 时调用方应提醒用户：这次新增可能作废了此文件上的某个
    /// 其它密码（如恢复码）。不能断言「一定作废了」，那同样是我们不知道
    /// 的事；只能如实说「可能」。
    ///
    /// `change` 不会：新密码就写在旧密码腾出来的槽上。可管理模式也不会：
    /// 槽位目录说得清哪个是空的。
    pub may_have_evicted: bool,
}

/// 未被 `keep` 覆盖的那些槽怎么处理。
///
/// # 为什么要做成显式选择，而不是默认某一种
///
/// 两种处理方式的后果**都不可逆**，且方向相反：一个会永久丢失用户可能
/// 依赖的恢复码，另一个会让用户以为「删掉的密码」其实还留着。调用方必须
/// 明确表态，不能靠一个容易漏看的布尔默认值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OtherSlots {
    /// 原样搬运：把不属于 `keep` 的槽逐字节复制过去。
    ///
    /// 用于 `add` / `change`——用户只想动自己这一个密码，不该殃及
    /// 这个文件上的恢复码或别人的密码。
    ///
    /// # 为什么不需要先认出那些槽
    ///
    /// 每个 slot 的密文由 `(KEK, file_uuid, slot_index)` 唯一确定，
    /// 与相邻槽无关；而本函数保留原 FEK，所以旧槽里包的还是同一个 FEK。
    /// 头部 MAC 的密钥同样由 FEK 派生，搬完重算一次即自洽。
    ///
    /// **「保住某个槽」与「知道某个槽是什么」是两件事，前者不需要后者。**
    ///
    /// 代价是保留只能**无差别**：当初给同事配的临时密码也会一起留下。
    /// 想清掉特定密码，本模式做不到（格式上分不清谁是谁），只能整体
    /// [`OtherSlots::Discard`] 或换 FEK 重新加密。
    ///
    /// # 边界：钥匙变多时仍可能顶掉一个槽
    ///
    /// `add` 的新密码写在当前密码的下一个槽。实测：slot0=主密码、
    /// slot1=恢复码的文件，`add` 一个新密码后恢复码没了。
    ///
    /// 这个边界在可否认模式下**绕不开**：我们分不清哪个下标是空的，没有
    /// 「找个真空位」这种操作可用。调用方应根据
    /// [`RewriteOutcome::may_have_evicted`] 提醒用户。
    Carry,
    /// 用恢复码重设密码：新密码顶替日常密码，恢复码留下。
    ///
    /// 可管理模式按槽位目录清掉恢复码以外的全部；可否认模式分不清谁是谁，
    /// 只能写在 slot 0（加密时第一个密码的位置），其余照 [`OtherSlots::Carry`]
    /// 搬运。
    ///
    /// 不能用 `Carry` 代替：那样新密码会写进一个新的槽，忘掉的（或泄露的）
    /// 旧密码原封不动还能用。
    KeepRecovery,
    /// 全部丢弃，填随机字节——即「只留下 `keep` 里这些」。
    ///
    /// 用于 `remove`。UI 文案必须点明这会作废**包括恢复码在内**的其它
    /// 全部密码，否则用户以为只是删掉了某个协作者。
    Discard,
}

/// 新加进来的钥匙怎么记、写在哪。
#[derive(Debug, Clone, Copy)]
pub struct Newcomer {
    /// 记进槽位目录的类型。可否认模式没有目录，用不上它。
    pub kind: SlotKind,
    /// 可管理模式下指定写到哪个槽。整棵树的文件与边车必须写在同一个下标上，
    /// 否则之后按下标删除时会删到别的钥匙。`None` 表示自己找空槽。
    pub slot: Option<usize>,
}

impl Newcomer {
    /// 一个日常密码，位置自选。
    pub const PASSWORD: Self = Self { kind: SlotKind::Vault, slot: None };
}

/// 一个槽位要怎么处理。
///
/// 不 derive Clone：`Kek` 刻意没有 Clone（密钥不该被随手复制），调用方
/// 按引用传这个切片即可。
#[derive(Debug)]
pub enum SlotPlan {
    /// 保留这个槽位的原有字节。
    ///
    /// 原样搬运，不需要知道它属于谁——「保住某个槽」与「知道某个槽是
    /// 什么」是两件事，前者不需要后者。
    Keep,
    /// 把这个槽位换成给定的 KEK。
    Write(Kek),
    /// 清空这个槽位（填随机，目录里应相应记成 Empty）。
    Clear,
}

/// 每个下标的处置方案。文件的 slot 区与树形模式的边车共用同一套判断——
/// 两处各写一份的话，迟早出现「恢复码开得了文件、开不了目录名」。
#[derive(Debug)]
pub(crate) struct Layout {
    pub plans: Vec<SlotPlan>,
    /// 改写后的槽位目录。可否认模式为 `None`。
    pub directory: Option<SlotDirectory>,
    /// 见 [`RewriteOutcome::may_have_evicted`]。
    pub may_have_evicted: bool,
    /// `keep` 里有几把钥匙留在了原来的槽上。
    pub seated: usize,
}

/// 把「改写后哪些钥匙能打开」落实成每个下标怎么处理。
///
/// 三条规则，缺一条就是一个实际发生过的缺陷：
///
/// 1. `keep` 里已经在用的钥匙**留在原来的槽**。原来的实现总把 `keep` 写到
///    slot 0..n：同事用 slot 1 的密码 B 去 `add`，会把 slot 0 上主人的密码盖掉。
/// 2. 解锁用的钥匙不在 `keep` 里，说明它要作废：它占的**每一个**槽都清掉，
///    新钥匙写进腾出来的位置。原来的实现写 slot 0，于是用 B 改密码毁掉的是
///    A，而 B 还能用。
/// 3. 没有腾出来的槽时，可管理模式按目录找空槽；可否认模式从当前钥匙往后
///    找，最后才轮到前面——slot 0 几乎总是主密码。
///
/// `unlocked` 是解锁命中的那把，`holds(k, i)` 回答「k 能不能解开现有的 slot i」。
///
/// # Errors
///
/// - `keep` 为空或超过 8 个
/// - 可管理模式下没有空槽了
pub(crate) fn plan_slots(
    keep: &[Kek],
    unlocked: Option<&Kek>,
    holds: &dyn Fn(&Kek, usize) -> bool,
    directory: Option<&SlotDirectory>,
    others: OtherSlots,
    newcomer: Newcomer,
) -> Result<Layout> {
    if keep.is_empty() {
        return Err(Error::MalformedHeader {
            reason: "refusing to leave a file with zero key slots; it could never be opened again",
        });
    }
    if keep.len() > SLOT_COUNT {
        return Err(Error::TooManySlots { got: keep.len(), max: SLOT_COUNT });
    }

    let mut dir = directory.cloned();
    let kind_at = |d: &Option<SlotDirectory>, i: usize| {
        d.as_ref().and_then(|d| d.get(i)).map_or(SlotKind::Empty, |e| e.kind)
    };
    let mut plans: Vec<SlotPlan> = (0..SLOT_COUNT)
        .map(|i| match others {
            OtherSlots::Carry => SlotPlan::Keep,
            OtherSlots::Discard => SlotPlan::Clear,
            OtherSlots::KeepRecovery => {
                if dir.is_none() || kind_at(&dir, i) == SlotKind::Recovery {
                    SlotPlan::Keep
                } else {
                    SlotPlan::Clear
                }
            }
        })
        .collect();
    let slots_of = |k: &Kek| (0..SLOT_COUNT).filter(|i| holds(k, *i)).collect::<Vec<_>>();
    let put = |plans: &mut Vec<SlotPlan>, i: usize, p: SlotPlan| {
        if let Some(slot) = plans.get_mut(i) {
            *slot = p;
        }
    };

    let current = unlocked.map(slots_of).unwrap_or_default();
    // 规则 1：已经在用的留在原位
    let mut taken = [false; SLOT_COUNT];
    let mut fresh: Vec<&Kek> = Vec::new();
    for k in keep {
        let Some(i) = slots_of(k).into_iter().next() else {
            fresh.push(k);
            continue;
        };
        put(&mut plans, i, SlotPlan::Keep);
        if let Some(t) = taken.get_mut(i) {
            *t = true;
        }
        if let Some(d) = dir.as_mut() {
            // 旧版本改写树里的文件时没有同步目录，这里顺手纠正：手上这把
            // 钥匙确实占着这个槽，目录不能说它是空的
            if others == OtherSlots::KeepRecovery && current.contains(&i) {
                d.set(i, SlotEntry::of(SlotKind::Recovery))?;
            } else if !d.get(i).is_some_and(|e| e.kind.is_occupied()) {
                d.set(i, SlotEntry::of(SlotKind::Vault))?;
            }
        }
    }

    let seated = taken.iter().filter(|t| **t).count();

    // 规则 2：要作废的钥匙，占的每个槽都清掉
    let is_taken = |taken: &[bool; SLOT_COUNT], i: usize| taken.get(i).copied().unwrap_or(true);
    let mut freed: Vec<usize> = Vec::new();
    if !current.iter().any(|i| is_taken(&taken, *i)) {
        for i in &current {
            put(&mut plans, *i, SlotPlan::Clear);
            freed.push(*i);
        }
    }

    // 目录跟着清场走，这样下面「目录说是空的」就等于「真的可以写」
    if let Some(d) = dir.as_mut() {
        for (i, p) in plans.iter().enumerate() {
            if matches!(p, SlotPlan::Clear) {
                d.set(i, SlotEntry::empty())?;
            }
        }
    }

    // 规则 3：新来的钥匙写在哪
    let from = current.first().copied().unwrap_or(0);
    let mut may_have_evicted = false;
    let mut freed = freed.into_iter();
    for k in fresh {
        let vacant = |taken: &[bool; SLOT_COUNT], i: usize| {
            !is_taken(taken, i) && !kind_at(&dir, i).is_occupied()
        };
        let at = if let Some(i) = freed.next() {
            i
        } else if dir.is_some() {
            newcomer
                .slot
                .filter(|i| vacant(&taken, *i))
                .or_else(|| (0..SLOT_COUNT).find(|i| vacant(&taken, *i)))
                .ok_or(Error::TooManySlots { got: SLOT_COUNT.saturating_add(1), max: SLOT_COUNT })?
        } else {
            let first = (others == OtherSlots::KeepRecovery).then_some(0);
            let i = first
                .into_iter()
                .chain(from.saturating_add(1)..SLOT_COUNT)
                .chain((0..=from).rev())
                .find(|i| !is_taken(&taken, *i))
                .ok_or(Error::TooManySlots { got: SLOT_COUNT.saturating_add(1), max: SLOT_COUNT })?;
            // 清场本来就要作废其它全部，谈不上「意外顶掉」
            may_have_evicted |= others != OtherSlots::Discard;
            i
        };
        put(&mut plans, at, SlotPlan::Write(k.duplicate()));
        if let Some(t) = taken.get_mut(at) {
            *t = true;
        }
        if let Some(d) = dir.as_mut() {
            d.set(at, SlotEntry::of(newcomer.kind))?;
        }
    }

    Ok(Layout { plans, directory: dir, may_have_evicted, seated })
}

/// 改写「谁能打开这个文件」，保留原 FEK 与全部载荷。
///
/// `unlock` 用于解开现有文件（只需其中一个能命中）；`keep` 是改写后应当能打开
/// 该文件的 KEK。解锁命中的那把若不在 `keep` 里就会作废。其余槽按 `others`
/// 处理，每把钥匙落在哪个槽见 [`plan_slots`]。
///
/// 可管理模式的文件会同步更新槽位目录，新加的钥匙记成日常密码；要记成别的
/// 类型用 [`rewrite_slots_as`]。
///
/// # 为什么 `keep` 为空要报错而不是「清空所有密码」
///
/// 没有任何 slot 的文件永远无法再打开，等同于销毁数据。这种操作如果真的需要，
/// 应该由调用方明确地删除文件，而不是通过一次「移除密码」意外达成。
///
/// # Errors
///
/// - [`Error::TooManySlots`]：`keep` 超过 8 个，或可管理模式下没有空槽
/// - [`Error::NoMatchingSlot`]：`unlock` 里没有能解开该文件的 KEK
/// - [`Error::HeaderMacMismatch`]：原文件头部已被篡改
/// - [`Error::MalformedHeader`]：`keep` 为空，或文件头部字段非法
pub fn rewrite_slots(
    data: &[u8],
    unlock: &[Kek],
    keep: &[Kek],
    others: OtherSlots,
) -> Result<RewriteOutcome> {
    rewrite_slots_as(data, unlock, keep, others, Newcomer::PASSWORD)
}

/// 同 [`rewrite_slots`]，另外允许用私钥打开原文件。密码槽与公钥授权独立改写。
///
/// # Errors
///
/// 同 [`rewrite_slots`]。
pub fn rewrite_slots_with_keys(
    data: &[u8],
    unlock: &[Kek],
    private_keys: &[PrivateKey],
    keep: &[Kek],
    others: OtherSlots,
) -> Result<RewriteOutcome> {
    rewrite_opened(data, unlock, private_keys, keep, others, Newcomer::PASSWORD)
}

/// 同 [`rewrite_slots`]，另外指定新钥匙的类型与位置。
///
/// # Errors
///
/// 同 [`rewrite_slots`]。
pub fn rewrite_slots_as(
    data: &[u8],
    unlock: &[Kek],
    keep: &[Kek],
    others: OtherSlots,
    newcomer: Newcomer,
) -> Result<RewriteOutcome> {
    rewrite_opened(data, unlock, &[], keep, others, newcomer)
}

/// 直接改写磁盘文件的槽位，只读写头部，载荷原样搬运。
///
/// # Errors
///
/// 同 [`rewrite_slots`]；另外读写失败、或改写后 `keep` 里有一把打不开时返回，
/// 此时原文件不变。
pub fn rewrite_slots_file(
    path: &std::path::Path,
    unlock: &[Kek],
    keep: &[Kek],
    others: OtherSlots,
    newcomer: Newcomer,
) -> Result<RewriteOutcome> {
    let head = crate::scan::read_header_area(path)?;
    let out = rewrite_slots_as(&head, unlock, keep, others, newcomer)?;
    // 写回前逐把确认都能打开。顺序不能反——先覆盖再发现打不开，用户就同时
    // 失去了文件和访问权；也不能只验第一把，新增最容易犯的错是把原来那把挤掉
    for k in keep {
        crate::file::open(&out.bytes, &[k.duplicate()])?;
    }
    crate::file::replace_header_file(path, &out.bytes)?;
    Ok(out)
}

fn rewrite_opened(
    data: &[u8],
    unlock: &[Kek],
    private_keys: &[PrivateKey],
    keep: &[Kek],
    others: OtherSlots,
    newcomer: Newcomer,
) -> Result<RewriteOutcome> {
    // 完整走一遍 open：它会验证头部 MAC。绝不能跳过——若头部已被篡改，
    // 我们会把篡改后的字段连同新 MAC 一起签进去，等于替攻击者背书。
    let opened = crate::file::open_with_keys(data, unlock, private_keys)?;
    let header = FixedHeader::parse(data)?;
    let old_area = slot_area_of(data)?;

    let holds = |k: &Kek, i: usize| {
        let start = i.saturating_mul(SLOT_LEN);
        let Some(slot) = old_area.get(start..start.saturating_add(SLOT_LEN)) else { return false };
        let Ok(idx) = u16::try_from(i) else { return false };
        let key = k.derive_slot_key(&header.file_uuid, idx);
        matches!(header.cipher_id.decrypt(&key, &ZERO_NONCE, slot, &[]), Ok(Some(_)))
    };
    // 用私钥打开时没有「当前密码」：公钥访问槽的下标不能当成密码槽用
    let unlocked = opened.kek_index.and_then(|i| unlock.get(i));
    let directory =
        if opened.is_slot_managed() { Some(opened.slot_directory()?) } else { None };
    let layout = plan_slots(keep, unlocked, &holds, directory.as_ref(), others, newcomer)?;

    let mut out = match &layout.directory {
        Some(dir) => write_managed(data, &opened, &header, &layout.plans, dir)?,
        None => write_plans(data, &opened, &header, &layout.plans, None)?,
    };
    out.slot_used = keep.len();
    out.may_have_evicted = layout.may_have_evicted;
    // 留在原位的保留钥匙不算「来历不明」
    out.carried_opaque = out.carried_opaque.saturating_sub(layout.seated);

    // 解锁用的钥匙要作废时，写盘之前确认它真的打不开了。界面接下来会告诉用户
    // 「原密码已失效」，这句话必须是查过的
    if let Some(k) = unlocked
        && !keep.iter().any(|x| holds(x, usize::from(opened.slot_index)))
        && crate::file::open(&out.bytes, &[k.duplicate()]).is_ok()
    {
        return Err(Error::MalformedHeader {
            reason: "the replaced key still opens the rewritten file",
        });
    }
    Ok(out)
}

fn slot_area_of(data: &[u8]) -> Result<&[u8]> {
    let end = SLOT_AREA_OFFSET.saturating_add(SLOT_AREA_LEN);
    data.get(SLOT_AREA_OFFSET..end).ok_or(Error::Truncated {
        context: "key slot area",
        need: end,
        got: data.len(),
    })
}

/// 按方案写出新文件：重建 slot 区、可选地换掉 TLV 区、重算头部 MAC。
///
/// 载荷原样搬运，不做任何「顺手整理」：本操作的可验证性质就是「除 slot 区、
/// 槽位目录和 MAC 外一字节不变」。
fn write_plans(
    data: &[u8],
    opened: &crate::file::OpenedFile,
    header: &FixedHeader,
    plans: &[SlotPlan],
    new_tlv: Option<Vec<u8>>,
) -> Result<RewriteOutcome> {
    let old_area = slot_area_of(data)?;
    let mut w = Writer::with_capacity(SLOT_AREA_LEN);
    let mut carried = 0usize;
    let mut used = 0usize;
    for (i, plan) in plans.iter().enumerate() {
        match plan {
            // **下标必须对齐**：slot 的包裹密钥含 slot_index，搬到别的下标上
            // 就再也解不开了。所以按 i 对 i 复制，绝不能「压缩到前面」
            SlotPlan::Keep => {
                let start = i.saturating_mul(SLOT_LEN);
                match old_area.get(start..start.saturating_add(SLOT_LEN)) {
                    Some(slot) => {
                        w.bytes(slot);
                        carried = carried.saturating_add(1);
                        used = used.saturating_add(1);
                    }
                    // 旧区短于预期（理论上不可能）。退回随机而不是报错：
                    // 宁可多丢一个来历不明的槽也不要整个操作失败
                    None => {
                        w.random(SLOT_LEN);
                    }
                }
            }
            SlotPlan::Write(kek) => {
                let idx = u16::try_from(i)
                    .map_err(|_| Error::TooManySlots { got: i, max: SLOT_COUNT })?;
                let wrap_key = kek.derive_slot_key(&header.file_uuid, idx);
                let wrapped = header.cipher_id.encrypt(
                    &wrap_key,
                    &ZERO_NONCE,
                    opened.fek().as_key().as_bytes(),
                    &[],
                )?;
                w.bytes(&wrapped);
                used = used.saturating_add(1);
            }
            // 空槽必须是随机而非零。可管理模式下同样成立：目录是加密的，
            // 但 slot 区不是——填零照样能被数出用了几个槽
            SlotPlan::Clear => {
                w.random(SLOT_LEN);
            }
        }
    }
    let slot_area = w.into_vec();
    debug_assert_eq!(slot_area.len(), SLOT_AREA_LEN, "slot 区必须恰好 384 字节");

    let tlv_end = TLV_AREA_OFFSET.saturating_add(header.tlv_len as usize);
    let old_tlv = data.get(TLV_AREA_OFFSET..tlv_end).ok_or(Error::Truncated {
        context: "tlv area",
        need: tlv_end,
        got: data.len(),
    })?;
    let fixed = data.get(..FIXED_HEADER_LEN).ok_or(Error::Truncated {
        context: "fixed header",
        need: FIXED_HEADER_LEN,
        got: data.len(),
    })?;
    let payload_start = tlv_end.saturating_add(HEADER_MAC_LEN);
    let payload = data.get(payload_start..).ok_or(Error::Truncated {
        context: "payload",
        need: payload_start,
        got: data.len(),
    })?;

    let mut covered = Writer::with_capacity(header.header_len as usize);
    covered.bytes(fixed).bytes(&slot_area).bytes(new_tlv.as_deref().unwrap_or(old_tlv));
    let mac_key = opened.fek().derive_header_mac_key(&header.file_uuid);
    let mac = header_mac(&mac_key, covered.as_slice());

    let mut out =
        Writer::with_capacity((header.header_len as usize).saturating_add(payload.len()));
    out.bytes(covered.as_slice()).bytes(&mac).bytes(payload);
    let bytes = out.into_vec();

    debug_assert_eq!(bytes.len(), data.len(), "slot 改写不得改变文件长度");
    Ok(RewriteOutcome {
        bytes,
        opened_slot: opened.slot_index,
        slot_used: used,
        carried_opaque: carried,
        may_have_evicted: false,
    })
}

/// 按槽位目录精确改写 slot 区（可管理模式，规范 §3.5）。
///
/// # 与 [`rewrite_slots`] 的区别
///
/// 那个只问「改写后哪些钥匙能打开」，其余槽位**无差别**地整体搬运或整体
/// 丢弃。它做不到「删掉协作者 B 而保住恢复码」。
///
/// 这里要求调用方给出**每个下标**的处置方案，所以能精确管理。前提是
/// 文件处于可管理模式、有一份槽位目录告诉调用方谁在哪个下标上。
///
/// # 为什么下标不能重排
///
/// 包裹密钥含 `slot_index`，一个槽搬到别的下标上就再也解不开了。所以
/// `plans[i]` 严格对应 slot i，`Keep` 是原地保留而不是「挪到前面去」。
/// 这也意味着删除之后会留下空洞——那不是缺陷，`SlotDirectory::first_free`
/// 正是为了把空洞重新用起来，这也是可管理模式下 `add` 不必再赌下标的原因。
///
/// # Errors
///
/// - `plans` 长度不是 [`SLOT_COUNT`]
/// - 改写后一个槽位都不剩（会留下永远打不开的文件）
/// - `unlock` 打不开这个文件，或头部 MAC 校验失败
/// - 文件不是可管理模式（没有槽位目录可替换）
pub fn rewrite_slots_managed(
    data: &[u8],
    unlock: &[Kek],
    plans: &[SlotPlan],
    new_directory: &crate::slotdir::SlotDirectory,
) -> Result<RewriteOutcome> {
    // 完整走一遍 open：它会验证头部 MAC。绝不能跳过——若头部已被篡改，
    // 我们会把篡改后的字段连同新 MAC 一起签进去，等于替攻击者背书
    let opened = crate::file::open(data, unlock)?;
    let header = FixedHeader::parse(data)?;
    write_managed(data, &opened, &header, plans, new_directory)
}

/// [`rewrite_slots_managed`] 的主体，文件已经打开并验证过。
fn write_managed(
    data: &[u8],
    opened: &crate::file::OpenedFile,
    header: &FixedHeader,
    plans: &[SlotPlan],
    new_directory: &crate::slotdir::SlotDirectory,
) -> Result<RewriteOutcome> {
    if plans.len() != SLOT_COUNT {
        return Err(Error::TooManySlots { got: plans.len(), max: SLOT_COUNT });
    }
    // 一个都不留等于销毁数据。写出去之后才发现打不开，用户同时失去了
    // 文件和访问权，所以在这里就拦住
    if !plans.iter().any(|p| matches!(p, SlotPlan::Keep | SlotPlan::Write(_))) {
        return Err(Error::MalformedHeader {
            reason: "refusing to leave a file with zero key slots; it could never be opened again",
        });
    }

    // 只剩设备密钥也等于销毁数据，只是代价延迟到换机器那天。
    //
    // 设备密钥绑在这台机器的 OS 密钥库上：换机器、重装系统或重置系统
    // 生物识别——任一发生它就永久解不开，而且**无法恢复**。那时若
    // 没有密码或恢复码，数据彻底拿不回来。
    //
    // 用户很容易走到这一步：按指纹进来、看着清单觉得「密码反正记不住，
    // 删了吧」。删的那一刻什么都正常，代价几个月后才显现。
    //
    // 这一层拦得住，是因为可管理模式的目录记着每个槽是什么类型。可否认
    // 模式拦不住（那里分不清谁是谁），所以那条路径上只能靠 UI 警示。
    {
        let surviving: Vec<crate::slotdir::SlotKind> = (0..SLOT_COUNT)
            .filter(|i| {
                plans
                    .get(*i)
                    .is_some_and(|p| matches!(p, SlotPlan::Keep | SlotPlan::Write(_)))
            })
            .filter_map(|i| new_directory.get(i).map(|e| e.kind))
            .filter(|k| k.is_occupied())
            .collect();
        // 全是设备密钥才拦。留着一个密码、一个恢复码或任何其它类型都放行——
        // 那些都能在换机器之后重新用上
        if !surviving.is_empty()
            && surviving
                .iter()
                .all(|k| *k == crate::slotdir::SlotKind::Device)
        {
            return Err(Error::MalformedHeader {
                reason: "refusing to leave only device keys; they stop working when the machine, \
                         OS or biometrics change, and there would be no way back in",
            });
        }
    }

    if !header.has_flag(crate::header::flags::SLOT_DIRECTORY) {
        return Err(Error::MissingTlv { tlv_type: crate::tlv::types::SLOT_DIRECTORY });
    }

    // TLV 区：换掉槽位目录那一条的密文，其余字节原样。
    //
    // 直接替换密文段而不是重建整个 TLV 区：后者会重排条目顺序、改变
    // 长度，而本操作的可验证性质是「文件长度不变」。槽位目录定长 24
    // 字节，同一 AEAD 下密文长度也固定，所以就地替换是安全的
    let tlv_end = TLV_AREA_OFFSET.saturating_add(header.tlv_len as usize);
    let tlv_blob = data.get(TLV_AREA_OFFSET..tlv_end).ok_or(Error::Truncated {
        context: "tlv area",
        need: tlv_end,
        got: data.len(),
    })?;
    let new_value = crate::tlv::encrypt_entry(
        crate::tlv::types::SLOT_DIRECTORY,
        crate::tlv::tlv_flags::CRITICAL,
        &new_directory.encode(),
        opened.fek(),
        header.cipher_id,
    )?
    .value;
    let new_tlv = replace_tlv_value(tlv_blob, crate::tlv::types::SLOT_DIRECTORY, &new_value)?;

    write_plans(data, opened, header, plans, Some(new_tlv))
}

/// 就地替换某个 TLV 条目的 value，其余字节原样保留。
///
/// 要求新旧 value 等长——调用方负责保证（槽位目录定长）。不等长时报错
/// 而不是尽力而为：长度一变，`header_len` 与 `tlv_len` 就都对不上了，
/// 而那两个字段在固定头里，改它们等于重写整个文件。
fn replace_tlv_value(blob: &[u8], want_type: u16, new_value: &[u8]) -> Result<Vec<u8>> {
    let mut out = blob.to_vec();
    let mut at = 0usize;
    while at.saturating_add(crate::tlv::TLV_HEADER_LEN) <= blob.len() {
        let t = u16::from_le_bytes([
            *blob.get(at).unwrap_or(&0),
            *blob.get(at.saturating_add(1)).unwrap_or(&0),
        ]);
        let len = u32::from_le_bytes([
            *blob.get(at.saturating_add(4)).unwrap_or(&0),
            *blob.get(at.saturating_add(5)).unwrap_or(&0),
            *blob.get(at.saturating_add(6)).unwrap_or(&0),
            *blob.get(at.saturating_add(7)).unwrap_or(&0),
        ]) as usize;
        let vstart = at.saturating_add(crate::tlv::TLV_HEADER_LEN);
        let vend = vstart.saturating_add(len);
        if vend > blob.len() {
            break;
        }
        if t == want_type {
            if len != new_value.len() {
                return Err(Error::MalformedTlv {
                    tlv_type: want_type,
                    reason: "slot directory length changed; header_len would no longer match",
                });
            }
            out.get_mut(vstart..vend)
                .ok_or(Error::MalformedTlv {
                    tlv_type: want_type,
                    reason: "tlv value out of range",
                })?
                .copy_from_slice(new_value);
            return Ok(out);
        }
        at = vend;
    }
    Err(Error::MissingTlv { tlv_type: want_type })
}
/// slot 区在文件中的字节范围，供调用方做「只有这一段变了」的校验。
#[must_use]
pub const fn slot_area_range() -> (usize, usize) {
    (SLOT_AREA_OFFSET, SLOT_AREA_OFFSET + SLOT_AREA_LEN)
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::indexing_slicing, reason = "测试断言需要")]
mod tests {
    use super::*;
    use crate::crypto::{Argon2Params, SecretKey};
    use crate::file::{EncryptOptions, RandomMaterial, encrypt};

    fn kek(seed: u8) -> Kek {
        // 直接构造 KEK，避开 Argon2 的开销：本模块的逻辑与 KEK 怎么来的无关
        Kek::from_key(SecretKey::from_bytes(core::array::from_fn(|i| {
            (i as u8).wrapping_mul(31) ^ seed
        })))
    }

    fn sample(keks: &[Kek]) -> Vec<u8> {
        let plain: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        let opts = EncryptOptions {
            argon2: Argon2Params { m_kib: 8, t: 1, p: 1 },
            ..Default::default()
        };
        encrypt(&plain, keks, &[7u8; 16], &opts, &RandomMaterial::generate())
            .unwrap()
            .bytes
    }

    /// 加了新密码后，新旧密码都要能打开。
    ///
    /// 不这样会怎样：只测新密码可用，就无法发现「重建 slot 区时把原密码
    /// 漏掉了」——而这正是 add 最容易出的错。
    #[test]
    fn add_keeps_both_passwords() {
        let a = kek(0x11);
        let b = kek(0x22);
        let data = sample(&[a.duplicate()]);

        let out = rewrite_slots(&data, &[a.duplicate()], &[a.duplicate(), b.duplicate()], OtherSlots::Carry).unwrap();

        assert!(crate::file::open(&out.bytes, &[a]).is_ok(), "原密码必须仍可用");
        assert!(crate::file::open(&out.bytes, &[b]).is_ok(), "新密码必须可用");
        assert_eq!(out.slot_used, 2);
    }

    /// 移除后被移除的密码必须真的打不开。
    ///
    /// 不这样会怎样：如果实现只是「把新集合写进前几个槽」而没有覆盖掉原来
    /// 更靠后的槽，被移除的密码依然能命中，remove 就是假的。
    #[test]
    fn removed_password_no_longer_opens() {
        let a = kek(0x33);
        let b = kek(0x44);
        let data = sample(&[a.duplicate(), b.duplicate()]);
        // 先确认两个都能开，否则后面的断言证明不了任何东西
        assert!(crate::file::open(&data, &[b.duplicate()]).is_ok());

        let out =
            rewrite_slots(&data, &[a.duplicate()], &[a.duplicate()], OtherSlots::Discard).unwrap();

        assert!(crate::file::open(&out.bytes, &[a]).is_ok(), "保留的密码应可用");
        let err = crate::file::open(&out.bytes, &[b]).unwrap_err();
        assert!(
            matches!(err, Error::NoMatchingSlot),
            "被移除的密码必须打不开，实际 {err:?}"
        );
    }

    /// 载荷与 file_uuid 必须逐字节不变——这是「不重写载荷」的可验证形式。
    ///
    /// 不这样会怎样：一旦有人图省事改成「解密再加密」，这条会立刻失败。
    #[test]
    fn payload_and_uuid_untouched() {
        let a = kek(0x55);
        let b = kek(0x66);
        let data = sample(&[a.duplicate()]);
        let out = rewrite_slots(&data, &[a.duplicate()], &[b], OtherSlots::Carry).unwrap();

        let h0 = FixedHeader::parse(&data).unwrap();
        let h1 = FixedHeader::parse(&out.bytes).unwrap();
        assert_eq!(h0.file_uuid, h1.file_uuid, "file_uuid 不得改变");
        assert_eq!(h0.base_nonce, h1.base_nonce, "base_nonce 不得改变");
        assert_eq!(data.len(), out.bytes.len(), "文件长度不得改变");

        let (lo, hi) = slot_area_range();
        assert_eq!(data[..lo], out.bytes[..lo], "固定头不得改变");
        let mac_end = h0.header_len as usize;
        let mac_start = mac_end - HEADER_MAC_LEN;
        assert_eq!(data[hi..mac_start], out.bytes[hi..mac_start], "TLV 区不得改变");
        assert_eq!(data[mac_end..], out.bytes[mac_end..], "载荷必须逐字节相同");
        assert_ne!(data[lo..hi], out.bytes[lo..hi], "slot 区应当变了");
        assert_ne!(
            data[mac_start..mac_end],
            out.bytes[mac_start..mac_end],
            "头部 MAC 应当随 slot 区一起变"
        );
    }

    /// 改写后明文仍能正确还原。
    ///
    /// 不这样会怎样：前面的断言只看结构，万一 FEK 包裹错了（例如包裹了
    /// 派生密钥而不是 FEK 本身），open 也可能通过，但解出来是垃圾。
    #[test]
    fn plaintext_still_decrypts() {
        let a = kek(0x77);
        let b = kek(0x88);
        let plain: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        let data = sample(&[a.duplicate()]);

        let out = rewrite_slots(&data, &[a], &[b.duplicate()], OtherSlots::Carry).unwrap();
        let opened = crate::file::open(&out.bytes, &[b]).unwrap();
        assert_eq!(opened.decrypt_all(&out.bytes).unwrap(), plain);
    }

    /// 空集合必须被拒绝：留下 0 个 slot 等于销毁文件。
    #[test]
    fn empty_keep_is_rejected() {
        let a = kek(0x99);
        let data = sample(&[a.duplicate()]);
        assert!(
            rewrite_slots(&data, &[a], &[], OtherSlots::Carry).is_err(),
            "keep 为空必须报错"
        );
    }

    /// 超过 8 个必须被拒绝，而不是静默丢掉多余的。
    #[test]
    fn too_many_slots_is_rejected() {
        let a = kek(0xAA);
        let data = sample(&[a.duplicate()]);
        let many: Vec<Kek> = (0..9).map(|i| kek(0xB0 + i)).collect();
        let err = rewrite_slots(&data, &[a], &many, OtherSlots::Carry).unwrap_err();
        assert!(matches!(err, Error::TooManySlots { got: 9, max: 8 }), "实际 {err:?}");
    }

    /// 拿不到能解开的密码时必须失败，不能产出一个新 slot 区。
    #[test]
    fn wrong_unlock_password_fails() {
        let a = kek(0xCC);
        let wrong = kek(0xDD);
        let data = sample(&[a]);
        let err =
            rewrite_slots(&data, &[wrong.duplicate()], &[wrong], OtherSlots::Carry).unwrap_err();
        assert!(matches!(err, Error::NoMatchingSlot), "实际 {err:?}");
    }

    /// 头部被篡改的文件必须拒绝改写。
    ///
    /// 不这样会怎样：若跳过 MAC 校验直接重建，我们会给篡改后的头部算一个
    /// 新的有效 MAC，把攻击者的修改「洗白」成合法文件。
    #[test]
    fn tampered_header_is_rejected() {
        let a = kek(0xEE);
        let mut data = sample(&[a.duplicate()]);
        // 改动固定头里的 plaintext_size（偏移 64，见 header 布局），
        // 它被 MAC 覆盖，因此必须被检出
        data[64] ^= 0x01;
        let err =
            rewrite_slots(&data, &[a.duplicate()], &[a], OtherSlots::Carry).unwrap_err();
        assert!(
            matches!(err, Error::HeaderMacMismatch | Error::MalformedHeader { .. }),
            "篡改必须被拒绝，实际 {err:?}"
        );
    }

    /// 空槽必须是随机填充，不能是零。
    ///
    /// 不这样会怎样：填零会让「这个文件只配了 1 个密码」从字节上直接可见，
    /// 可否认性当场失效。而这种回归不会让任何功能测试变红。
    #[test]
    fn unused_slots_are_random_not_zero() {
        let a = kek(0x12);
        let data = sample(&[a.duplicate()]);
        let out =
            rewrite_slots(&data, &[a.duplicate()], &[a], OtherSlots::Discard).unwrap();
        let (lo, hi) = slot_area_range();
        let pad = &out.bytes[lo + SLOT_LEN..hi];
        assert_eq!(pad.len(), SLOT_LEN * 7);
        assert!(pad.iter().any(|&b| b != 0), "空槽不得填零");

        // 两次改写的填充应当不同，否则说明填充不是每次新取的随机
        let out2 =
            rewrite_slots(&data, &[kek(0x12)], &[kek(0x12)], OtherSlots::Discard).unwrap();
        assert_ne!(
            &out.bytes[lo + SLOT_LEN..hi],
            &out2.bytes[lo + SLOT_LEN..hi],
            "两次改写的随机填充不应相同"
        );
    }

    /// 改写后的文件长度与 header_len 必须仍然自洽。
    #[test]
    fn header_len_still_consistent() {
        let a = kek(0x34);
        let data = sample(&[a.duplicate()]);
        let out =
            rewrite_slots(&data, &[a.duplicate()], &[a, kek(0x56)], OtherSlots::Carry).unwrap();
        let h = FixedHeader::parse(&out.bytes).unwrap();
        h.validate().unwrap();
        assert!(out.bytes.len() >= h.header_len as usize);
    }

    // ========================================================
    // OtherSlots::Carry —— 改密码不再抹掉认不出来的槽
    // ========================================================

    /// 改密码后，那个没参与重建的槽（如恢复码）必须仍然能打开文件。
    ///
    /// 不这样会怎样：这正是实测到的真缺陷——文件挂着「主密码 + 恢复码」，
    /// `key change` 只提供当前与新密码，恢复码被当作不认识的槽填成随机，
    /// 用户改一次密码就永久失去它，且只在真忘密码那天才发现。
    #[test]
    fn carry_preserves_unknown_slot_across_password_change() {
        let main = kek(0x41);
        let reco = kek(0x42); // 模拟恢复码：占 slot 1，改密码时不提供它
        let fresh = kek(0x43);
        let data = sample(&[main.duplicate(), reco.duplicate()]);
        // 基线：不先确认两个都能开，后面的断言证明不了任何东西
        assert!(crate::file::open(&data, &[reco.duplicate()]).is_ok(), "基线：恢复码应可用");

        let out =
            rewrite_slots(&data, &[main.duplicate()], &[fresh.duplicate()], OtherSlots::Carry)
                .unwrap();

        assert!(crate::file::open(&out.bytes, &[fresh]).is_ok(), "新密码必须可用");
        assert!(
            crate::file::open(&out.bytes, &[reco]).is_ok(),
            "没参与重建的槽必须被原样保住——这是本次改动的全部意义"
        );
        assert!(
            crate::file::open(&out.bytes, &[main]).is_err(),
            "旧主密码必须失效，否则 change 是假的"
        );
    }

    /// 被搬运的槽解出来的明文必须正确，不能只是「能打开」。
    ///
    /// 不这样会怎样：搬字节最怕「open 通过但解出垃圾」。若搬运时下标错位，
    /// AEAD 可能碰巧不报错（概率极低但不为零），而内容已经不对了。
    #[test]
    fn carried_slot_decrypts_correct_plaintext() {
        let main = kek(0x44);
        let reco = kek(0x45);
        let fresh = kek(0x46);
        let plain: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        let data = sample(&[main.duplicate(), reco.duplicate()]);

        let out = rewrite_slots(&data, &[main], &[fresh], OtherSlots::Carry).unwrap();
        let opened = crate::file::open(&out.bytes, &[reco]).unwrap();
        assert_eq!(opened.decrypt_all(&out.bytes).unwrap(), plain, "搬运后明文必须原样");
    }

    /// 搬运必须**下标对齐**，不能把后面的槽压缩到前面。
    ///
    /// 不这样会怎样：slot 的包裹密钥含 slot_index，搬到别的下标上就再也
    /// 解不开了。而文件看起来完全正常——长度对、MAC 对、新密码能开，
    /// 只有那个被搬错位的密码静默失效。这是最难查的一类缺陷。
    #[test]
    fn carry_keeps_slot_indices_aligned() {
        let main = kek(0x47);
        let far = kek(0x48);
        let fresh = kek(0x49);
        // 让 far 落在 slot 2（中间隔一个空槽），这样「压缩到前面」的错误
        // 实现会把它挪到 slot 1，从而解不开
        let filler = kek(0x4A);
        let data = sample(&[main.duplicate(), filler, far.duplicate()]);
        assert!(crate::file::open(&data, &[far.duplicate()]).is_ok(), "基线");

        let out = rewrite_slots(&data, &[main], &[fresh], OtherSlots::Carry).unwrap();

        assert!(
            crate::file::open(&out.bytes, &[far]).is_ok(),
            "slot 2 的槽必须仍在 slot 2 上，压缩到前面会让它永远解不开"
        );

        // 直接比字节：搬运意味着那几个槽逐字节不变
        let (lo, _) = slot_area_range();
        let s2 = lo + SLOT_LEN * 2;
        assert_eq!(
            &data[s2..s2 + SLOT_LEN],
            &out.bytes[s2..s2 + SLOT_LEN],
            "slot 2 必须逐字节原样"
        );
    }

    /// `Discard` 必须真的清场——这是 remove 赖以成立的性质。
    ///
    /// 不这样会怎样：两种策略若行为相同，`remove` 就成了假操作，用户以为
    /// 作废了别人的密码，实际对方照样能打开。
    #[test]
    fn discard_really_wipes_other_slots() {
        let main = kek(0x4B);
        let other = kek(0x4C);
        let data = sample(&[main.duplicate(), other.duplicate()]);

        let out =
            rewrite_slots(&data, &[main.duplicate()], &[main], OtherSlots::Discard).unwrap();

        let err = crate::file::open(&out.bytes, &[other]).unwrap_err();
        assert!(matches!(err, Error::NoMatchingSlot), "Discard 必须让其它密码失效，实际 {err:?}");
    }

    /// 两种策略必须产出不同的 slot 区，且 `carried_opaque` 如实反映。
    ///
    /// 不这样会怎样：若调用方传了策略却没生效（例如实现里写死一种），
    /// 上面两条测试各自都能过，只有并排比较才能发现它们其实走了同一条路。
    #[test]
    fn carry_and_discard_differ_observably() {
        let a = kek(0x4D);
        let b = kek(0x4E);
        let data = sample(&[a.duplicate(), b]);

        let carried =
            rewrite_slots(&data, &[a.duplicate()], &[a.duplicate()], OtherSlots::Carry).unwrap();
        let wiped =
            rewrite_slots(&data, &[a.duplicate()], &[a], OtherSlots::Discard).unwrap();

        assert_eq!(carried.carried_opaque, 7, "保留了 8-1=7 个来历不明的槽");
        assert_eq!(wiped.carried_opaque, 0, "清场不搬运任何槽");

        let (lo, hi) = slot_area_range();
        assert_ne!(
            &carried.bytes[lo..hi],
            &wiped.bytes[lo..hi],
            "两种策略必须产出不同的 slot 区"
        );
        // 搬运版的第 2..8 槽应与原文件逐字节相同
        assert_eq!(
            &data[lo + SLOT_LEN..hi],
            &carried.bytes[lo + SLOT_LEN..hi],
            "Carry 下未涉及的槽必须逐字节不变"
        );
    }

    /// `Carry` 下文件长度与可否认性仍然成立。
    ///
    /// 不这样会怎样：搬运若多写或少写字节，slot 区就不再是 384，
    /// 而 header_len 是明文可见的——长度一变，「用了几个密码」就泄露了。
    #[test]
    fn carry_preserves_length_and_slot_area_size() {
        let a = kek(0x4F);
        let data = sample(&[a.duplicate()]);
        let out = rewrite_slots(&data, &[a.duplicate()], &[a], OtherSlots::Carry).unwrap();

        assert_eq!(out.bytes.len(), data.len(), "文件长度不得改变");
        let (lo, hi) = slot_area_range();
        assert_eq!(hi - lo, SLOT_LEN * 8, "slot 区必须恒为 8 槽");
        let h = FixedHeader::parse(&out.bytes).unwrap();
        h.validate().unwrap();
    }

    /// `keep` 增长时会顶掉靠前的槽，这个边界必须被如实报告。
    ///
    /// 这是端到端验证抓出来的：文件是 slot0=主密码、slot1=恢复码，
    /// 再 `add` 一个新密码（keep=[主, 新]）→ 新密码写进 slot1，恢复码没了。
    ///
    /// 不这样会怎样：`add` 看起来是纯增量操作，用户完全想不到它会顶掉
    /// 一个自己看不见的槽。若不报告，这就是又一个「静默毁掉恢复码」——
    /// 与本次改动要修的缺陷同类，只是触发路径换成了 add。
    ///
    /// 绕不开的原因见 [`OtherSlots::Carry`] 的文档：包裹密钥绑定下标，
    /// 而我们分不清哪个下标是空的。
    #[test]
    fn carry_reports_possible_eviction_when_keep_grows() {
        let main = kek(0x51);
        let reco = kek(0x52); // 占 slot 1
        let extra = kek(0x53);
        let data = sample(&[main.duplicate(), reco.duplicate()]);

        // add：新密码写在当前密码的下一个槽，正好是恢复码所在的 slot 1
        let grown = rewrite_slots(
            &data,
            &[main.duplicate()],
            &[main.duplicate(), extra],
            OtherSlots::Carry,
        )
        .unwrap();
        assert!(grown.may_have_evicted, "keep 增长必须如实报告可能顶掉了槽");
        assert!(
            crate::file::open(&grown.bytes, &[reco.duplicate()]).is_err(),
            "确认这个边界真实存在——若哪天能保住了，本断言会提醒来更新文档"
        );

        // change：新密码写在旧密码腾出来的槽上
        let same = rewrite_slots(&data, &[main.duplicate()], &[kek(0x54)], OtherSlots::Carry)
            .unwrap();
        assert!(!same.may_have_evicted, "只保留一个密码时不该报告顶掉");
        assert!(
            crate::file::open(&same.bytes, &[reco]).is_ok(),
            "change 必须保住 slot 1 上的恢复码"
        );
    }

    /// 用第二个密码改密码：换掉的必须是它自己，不能是第一个。
    ///
    /// 不这样会怎样：新密码总写到 slot 0，主人的密码 A 被盖掉，而本该作废的
    /// B 原封不动还能用——与界面说的正好相反，用户收不到任何提示。
    #[test]
    fn change_with_the_second_password_replaces_only_itself() {
        let (a, b, c) = (kek(0x61), kek(0x62), kek(0x63));
        let data = sample(&[a.duplicate(), b.duplicate()]);
        let out =
            rewrite_slots(&data, &[b.duplicate()], &[c.duplicate()], OtherSlots::Carry).unwrap();
        assert!(crate::file::open(&out.bytes, &[a]).is_ok(), "第一个密码不该受影响");
        assert!(crate::file::open(&out.bytes, &[b]).is_err(), "被换掉的密码必须打不开");
        assert_eq!(crate::file::open(&out.bytes, &[c]).unwrap().slot_index, 1, "就地替换");
        assert!(!out.may_have_evicted, "写在自己腾出来的槽上，没有顶掉谁");
    }

    /// 用第二个密码添加密码：两个旧密码都要留下。
    ///
    /// 不这样会怎样：保留的钥匙按顺序写到 slot 0、1，B 被搬到 slot 0 盖掉 A。
    #[test]
    fn add_with_the_second_password_keeps_the_first() {
        let (a, b, c) = (kek(0x64), kek(0x65), kek(0x66));
        let data = sample(&[a.duplicate(), b.duplicate()]);
        let out = rewrite_slots(
            &data,
            &[b.duplicate()],
            &[b.duplicate(), c.duplicate()],
            OtherSlots::Carry,
        )
        .unwrap();
        for (name, k) in [("a", a), ("b", b), ("c", c)] {
            assert!(crate::file::open(&out.bytes, &[k]).is_ok(), "{name} 应当还能打开");
        }
        assert!(out.may_have_evicted, "slot 2 上原来是什么我们不知道，要如实说");
    }

    /// 最后一个槽上的密码添加新密码时要往前找，而且先不动 slot 0。
    ///
    /// 不这样会怎样：往后没有位置就报「槽满了」；或者绕回 slot 0，把几乎
    /// 肯定存在的主密码盖掉。
    #[test]
    fn add_from_the_last_slot_searches_backwards() {
        let keys: Vec<Kek> = (0..8).map(|i| kek(0x70 + i)).collect();
        let data = sample(&keys);
        let last = &keys[7];
        let out = rewrite_slots(
            &data,
            &[last.duplicate()],
            &[last.duplicate(), kek(0x7F)],
            OtherSlots::Carry,
        )
        .unwrap();
        assert_eq!(crate::file::open(&out.bytes, &[kek(0x7F)]).unwrap().slot_index, 6);
        assert!(crate::file::open(&out.bytes, &[keys[0].duplicate()]).is_ok());
    }

    /// 用恢复码重设密码：忘掉的旧密码要作废，恢复码要留下。
    ///
    /// 不这样会怎样：新密码若只是写进一个新槽，用户以为旧密码已经换掉了，
    /// 而它（可能正是因为泄露才重设的）还能用。
    #[test]
    fn keep_recovery_replaces_the_forgotten_password() {
        let (old, reco, new) = (kek(0x67), kek(0x68), kek(0x69));
        let data = sample(&[old.duplicate(), reco.duplicate()]);
        let out = rewrite_slots(
            &data,
            &[reco.duplicate()],
            &[new.duplicate(), reco.duplicate()],
            OtherSlots::KeepRecovery,
        )
        .unwrap();
        assert!(crate::file::open(&out.bytes, &[new]).is_ok());
        assert!(crate::file::open(&out.bytes, &[reco]).is_ok(), "恢复码必须留下");
        assert!(crate::file::open(&out.bytes, &[old]).is_err(), "旧密码必须作废");
    }

    fn managed_sample(keks: &[Kek], kinds: &[SlotKind]) -> Vec<u8> {
        let mut dir = SlotDirectory::new();
        for (i, k) in kinds.iter().enumerate() {
            dir.set(i, SlotEntry::of(*k)).unwrap();
        }
        let opts =
            EncryptOptions { slot_directory: Some(dir.encode()), ..EncryptOptions::default() };
        encrypt(b"managed", keks, &[7u8; 16], &opts, &RandomMaterial::generate()).unwrap().bytes
    }

    /// 可管理模式的文件也能走 `rewrite_slots`，目录必须跟着更新。
    ///
    /// 不这样会怎样：树形模式改密码走的正是这条路。目录不更新，下次就会把
    /// 占着的槽当成空槽，或者按目录删错一把钥匙。
    #[test]
    fn managed_files_keep_their_directory_in_sync() {
        let (a, reco, dev) = (kek(0x6A), kek(0x6B), kek(0x6C));
        let data = managed_sample(
            &[a.duplicate(), reco.duplicate()],
            &[SlotKind::Vault, SlotKind::Recovery],
        );
        let out = rewrite_slots_as(
            &data,
            &[a.duplicate()],
            &[a.duplicate(), dev.duplicate()],
            OtherSlots::Carry,
            Newcomer { kind: SlotKind::Device, slot: None },
        )
        .unwrap();
        for k in [a, reco, dev] {
            assert!(crate::file::open(&out.bytes, &[k]).is_ok(), "目录说得清空槽，不该顶掉谁");
        }
        let dir =
            crate::file::open(&out.bytes, &[kek(0x6A)]).unwrap().slot_directory().unwrap();
        assert_eq!(dir.get(1).unwrap().kind, SlotKind::Recovery);
        assert_eq!(dir.get(2).unwrap().kind, SlotKind::Device);
        assert!(!out.may_have_evicted);
    }

    /// 可管理模式满了要报错，不能挑一个盖掉。
    #[test]
    fn full_managed_file_refuses_another_key() {
        let keys: Vec<Kek> = (0..8).map(|i| kek(0x80 + i)).collect();
        let data = managed_sample(&keys, &[SlotKind::Vault; 8]);
        let err = rewrite_slots(
            &data,
            &[keys[0].duplicate()],
            &[keys[0].duplicate(), kek(0x8F)],
            OtherSlots::Carry,
        )
        .unwrap_err();
        assert!(matches!(err, Error::TooManySlots { .. }), "{err:?}");
    }

    /// `Discard` 永远不报告顶掉——它本来就是清场，语义上没有「意外」。
    #[test]
    fn discard_never_reports_eviction() {
        let a = kek(0x55);
        let b = kek(0x56);
        let data = sample(&[a.duplicate(), b.duplicate()]);
        let out =
            rewrite_slots(&data, &[a.duplicate()], &[a, b], OtherSlots::Discard).unwrap();
        assert!(
            !out.may_have_evicted,
            "Discard 的语义就是作废其它全部，不存在「意外顶掉」这回事"
        );
    }
}
