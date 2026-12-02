//! 首次设置向导动作（从 `app_main.rs` 拆出，2026-12-02；行为不变）。
//!
//! 只做搬运，不改逻辑：函数体与拆分前逐字节一致。

// 两个函数都挂在 Linux 输入循环上（见下方各自的 `#[cfg]`），非 Linux 下本模块没有内容。
#[cfg(target_os = "linux")]
use super::*;
/// 应用向导的一个动作（**键盘与鼠标共用这一条路**）。
///
/// 返回是否要把"向导已完成"落盘（走完与跳过都算完成，见调用方）。
///
/// 为什么抽出来：向导的动作原本写在事件循环的 `Setup` 分支里，
/// 而 §5.8 要给它加鼠标 —— 如果鼠标那条路自己再写一遍，
/// "按 1 选语言"与"点语言按钮"就会是两份实现，迟早分叉。
// 只在 Linux 的输入循环里被调用（键盘与鼠标两条路都在那儿），
// 而它内部用到的 `set_dns` 本身也是 Linux-only —— 按平台门控最诚实。
#[cfg(target_os = "linux")]
pub(crate) fn apply_setup_action(
    act: setup::Action,
    renderer: &mut draw::Renderer,
    ai_tx: &mpsc::Sender<AiEvent>,
    toast: &mut Option<(ToastMsg, Instant)>,
) -> bool {
    let mut mark_done = false;
    match act {
        setup::Action::None => {}
        setup::Action::Next => {
            if renderer.setup.advance() {
                mark_done = true;
            }
        }
        setup::Action::Back => renderer.setup.back(),
        setup::Action::SkipAll => {
            renderer.setup.finish();
            mark_done = true;
        }
        // 下面是"让用户做一次已有的设置操作"——**复用设置中心那条命中路径**
        // （`apply_hit`），本处不复制任何设置逻辑，否则两份必然分叉。
        setup::Action::SetLang(i) => {
            settings::apply_hit(
                &mut renderer.settings,
                &mut renderer.settings_page,
                settings::SettingsHit::Locale(i),
            );
            crate::i18n::set_lang(crate::i18n::Lang::from_locale(renderer.settings.locale));
        }
        setup::Action::TzShift(d) => {
            settings::apply_hit(
                &mut renderer.settings,
                &mut renderer.settings_page,
                settings::SettingsHit::TzShift(d),
            );
        }
        setup::Action::SetDark => {
            settings::apply_hit(
                &mut renderer.settings,
                &mut renderer.settings_page,
                settings::SettingsHit::ToggleDark,
            );
            // 先取值再调用：同一表达式里既 `&mut renderer` 又读它的字段会借不过
            let (dark, hc) = (renderer.settings.dark_mode, renderer.settings.high_contrast);
            apply_theme(renderer, dark, hc);
        }
        setup::Action::SetContrast => {
            settings::apply_hit(
                &mut renderer.settings,
                &mut renderer.settings_page,
                settings::SettingsHit::ToggleContrast,
            );
            let (dark, hc) = (renderer.settings.dark_mode, renderer.settings.high_contrast);
            apply_theme(renderer, dark, hc);
        }
        setup::Action::UseDefaultDns => {
            // 走与设置页同一条出口（`set_dns` → aetherd → resolv.conf）
            crate::app_service::set_dns(ai_tx.clone(), setup::DEFAULT_DNS.to_string());
            push_toast(
                toast,
                &mut renderer.notifs,
                toast_msg("正在写入默认 DNS…", "Writing the default DNS…"),
                notifications::Kind::Info,
            );
        }
    }
    mark_done
}

/// 把"向导已完成"落盘。**失败要大声说出来** ——
/// 否则下次开机又弹一遍，而用户不知道为什么。
#[cfg(target_os = "linux")]
pub(crate) fn save_setup_done(renderer: &mut draw::Renderer, toast: &mut Option<(ToastMsg, Instant)>) {
    renderer.settings.setup_done = true;
    if let Err(e) = renderer.settings.save(settings::SETTINGS_PATH) {
        eprintln!("[aether-compositor] 保存向导完成状态失败：{e}");
        push_toast(
            toast,
            &mut renderer.notifs,
            ToastMsg::new(
                format!("向导状态保存失败：{e}"),
                format!("Failed to save wizard state: {e}"),
            ),
            notifications::Kind::Err,
        );
    }
}
