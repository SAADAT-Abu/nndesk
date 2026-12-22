//! Shared pure policy for standalone app window relationships and foreground ownership.
//! @author kongweiguang

/// Window relationship facts shared by the discovery, activation, composition and input layers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowRelationRole {
    /// Self-drawn/explicit modals and owned standalone tool windows, which have their own stream
    /// slot and input ownership.
    IndependentModal,
    /// A transient menu/popup with verified strong ownership, which can be composited and inherits
    /// the parent window's input authorization.
    VerifiedTransient,
    /// An ownerless overlay associated only by style or area overlap; only visual display is
    /// allowed and input authorization is forbidden.
    WeaklyAssociatedOverlay,
    /// An unrelated sibling window with no verified relationship to the parent.
    UnrelatedSibling,
}

/// Raw style facts needed for classification, filled in by each platform adapter, without forgeable
/// remote window IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowRelationFacts<'a> {
    pub class_name: &'a str,
    pub has_owner: bool,
    pub owner_disabled: bool,
    pub popup_style: bool,
    pub tool_or_no_activate: bool,
    /// A visual hint for small blank windows that only the discovery layer can provide; foreground
    /// and input must explicitly pass false.
    pub visual_overlay_hint: bool,
}

/// Only treats the `#32768` system menu or a `WS_POPUP` with tool window/no-activate extended
/// styles as a transient style.
/// This function only describes style; it does not mean the owner is verified or input is allowed.
pub fn is_transient_popup(class_name: &str, popup_style: bool, tool_or_no_activate: bool) -> bool {
    class_name != "#32770" && (class_name == "#32768" || (popup_style && tool_or_no_activate))
}

/// Distinguishes the four kinds of window relationship from shared facts; an ownerless transient
/// style can only be downgraded to a weak association.
pub fn classify_window_relation(facts: WindowRelationFacts<'_>) -> WindowRelationRole {
    let transient = is_transient_popup(
        facts.class_name,
        facts.popup_style,
        facts.tool_or_no_activate,
    );
    if facts.has_owner && facts.class_name == "#32768" {
        return WindowRelationRole::VerifiedTransient;
    }
    if facts.owner_disabled || facts.class_name == "#32770" {
        return WindowRelationRole::IndependentModal;
    }
    match (facts.has_owner, transient) {
        (true, true) => WindowRelationRole::VerifiedTransient,
        (true, false) => WindowRelationRole::IndependentModal,
        (false, true) => WindowRelationRole::WeaklyAssociatedOverlay,
        (false, false) if facts.visual_overlay_hint => WindowRelationRole::WeaklyAssociatedOverlay,
        (false, false) => WindowRelationRole::UnrelatedSibling,
    }
}

/// Only verified strongly owned transients may inherit parent window input; modals, weak overlays
/// and unrelated sibling windows are always refused.
pub const fn relation_allows_parent_input(role: WindowRelationRole) -> bool {
    matches!(role, WindowRelationRole::VerifiedTransient)
}

/// Foreground observation facts of the target window or its transient overlays, filled in by each
/// platform adapter so modules never interpret window styles on their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ForegroundFacts<'a> {
    /// Current system foreground window handle.
    pub handle: u64,
    /// Native owner handle of the foreground window (empty when unowned).
    pub owner: Option<u64>,
    /// Process ID owning the foreground window.
    pub pid: u32,
    /// Whether the foreground window is visible.
    pub visible: bool,
    /// Whether the foreground window is minimized.
    pub minimized: bool,
    /// Whether the foreground window's owner is disabled by the current foreground modal.
    pub owner_disabled: bool,
    /// Foreground window class name, used to recognize the `#32768` menu and exclude the `#32770`
    /// modal.
    pub class_name: &'a str,
    /// Whether it has the `WS_POPUP` style.
    pub popup_style: bool,
    /// Whether it has the `WS_EX_TOOLWINDOW` or `WS_EX_NOACTIVATE` extended style.
    pub tool_or_no_activate: bool,
}

/// Returns whether the target window effectively has the foreground: it matches itself, or a
/// visible, non-minimized, strongly owned transient overlay in the same process matches.
/// Self-drawn modals, ownerless weak overlays, cross-process overlays and unrelated sibling windows
/// cannot impersonate the target foreground.
pub fn is_owned_effective_foreground(
    target_handle: u64,
    target_pid: u32,
    foreground: &ForegroundFacts<'_>,
) -> bool {
    if target_handle == 0 {
        return false;
    }
    if foreground.handle == target_handle {
        return true;
    }
    if target_pid == 0
        || foreground.pid != target_pid
        || foreground.owner != Some(target_handle)
        || !foreground.visible
        || foreground.minimized
    {
        return false;
    }
    relation_allows_parent_input(classify_window_relation(WindowRelationFacts {
        class_name: foreground.class_name,
        has_owner: foreground.owner.is_some(),
        owner_disabled: foreground.owner_disabled,
        popup_style: foreground.popup_style,
        tool_or_no_activate: foreground.tool_or_no_activate,
        visual_overlay_hint: false,
    }))
}
