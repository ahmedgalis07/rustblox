use eframe::egui::{self, CornerRadius, Sense};
use crate::theme::{lerp_color, pal, RED};
use crate::types::NavIcon;

pub fn nav_icon_source(icon: NavIcon) -> egui::ImageSource<'static> {
    match icon {
        NavIcon::Home => egui::include_image!("../../assets/nav_home.png"),
        NavIcon::Charts => egui::include_image!("../../assets/nav_charts.png"),
        NavIcon::Profile => egui::include_image!("../../assets/nav_profile.png"),
        NavIcon::Friends => egui::include_image!("../../assets/nav_friends.png"),
        NavIcon::Messages => egui::include_image!("../../assets/nav_messages.png"),
        NavIcon::Inventory => egui::include_image!("../../assets/nav_inventory.png"),
        NavIcon::Communities => egui::include_image!("../../assets/nav_communities.png"),
        NavIcon::Avatar => egui::include_image!("../../assets/nav_avatar.png"),
        NavIcon::Notifications => egui::include_image!("../../assets/nav_notifications.png"),
        NavIcon::Settings => egui::include_image!("../../assets/nav_settings.png"),
    }
}

pub fn nav_item(ui: &mut egui::Ui, icon: NavIcon, label: &str, selected: bool) -> bool {
    nav_item_badged(ui, icon, label, selected, 0, false)
}

pub fn nav_item_badged(
    ui: &mut egui::Ui,
    icon: NavIcon,
    label: &str,
    selected: bool,
    unread: usize,
    silent: bool,
) -> bool {
    // A wide sidebar gets Roblox-style rows (icon + label side by side);
    // a narrow one falls back to stacked icon tiles.
    if ui.available_width() >= 120.0 {
        nav_row(ui, icon, label, selected, unread, silent)
    } else {
        nav_tile(ui, icon, label, selected, unread, silent)
    }
}

fn paint_nav_icon(
    ui: &egui::Ui,
    icon: NavIcon,
    icon_rect: egui::Rect,
    color: egui::Color32,
    unread: usize,
    silent: bool,
) {
    let p = pal(ui);
    egui::Image::new(nav_icon_source(icon)).tint(color).paint_at(ui, icon_rect);
    if silent {
        ui.painter().line_segment(
            [
                egui::pos2(icon_rect.left() + 2.0, icon_rect.bottom() - 2.0),
                egui::pos2(icon_rect.right() - 2.0, icon_rect.top() + 2.0),
            ],
            egui::Stroke::new(1.8, RED),
        );
    }
    if unread > 0 {
        let dot_pos = egui::pos2(icon_rect.right() + 1.0, icon_rect.top() + 1.0);
        let badge_c = if silent { p.muted } else { RED };
        ui.painter().circle_filled(dot_pos, 4.5, p.bg);
        ui.painter().circle_filled(dot_pos, 3.5, badge_c);
    }
}

fn nav_row(
    ui: &mut egui::Ui,
    icon: NavIcon,
    label: &str,
    selected: bool,
    unread: usize,
    silent: bool,
) -> bool {
    let p = pal(ui);
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 52.0), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let id = ui.scope_id().with(("nav_item", label));
    let hover_t = ui.ctx().animate_bool(id.with("hover"), resp.hovered());
    let sel_t = ui.ctx().animate_bool(id.with("sel"), selected);
    let bg_t = hover_t.max(sel_t);
    let pill = rect.shrink2(egui::vec2(4.0, 2.0));
    if bg_t > 0.01 {
        let base_fill = lerp_color(p.hover_bg, p.selected_bg, sel_t);
        ui.painter()
            .rect_filled(pill, CornerRadius::same(10), base_fill.gamma_multiply(bg_t));
    }
    let color = lerp_color(p.muted, p.text, sel_t.max(hover_t * 0.8));
    let icon_rect = egui::Rect::from_center_size(
        egui::pos2(pill.left() + 26.0, pill.center().y),
        egui::vec2(24.0, 24.0),
    );
    paint_nav_icon(ui, icon, icon_rect, color, unread, silent);
    let font = if selected {
        egui::FontId::new(16.0, egui::FontFamily::Name("Bold".into()))
    } else {
        egui::FontId::proportional(16.0)
    };
    ui.painter().text(
        egui::pos2(icon_rect.right() + 16.0, pill.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        font,
        color,
    );
    if unread > 0 && !silent {
        let txt = if unread > 99 { "99+".to_string() } else { unread.to_string() };
        let galley = ui.painter().layout_no_wrap(
            txt,
            egui::FontId::new(11.0, egui::FontFamily::Name("Bold".into())),
            egui::Color32::WHITE,
        );
        let bw = (galley.size().x + 12.0).max(20.0);
        let badge = egui::Rect::from_center_size(
            egui::pos2(pill.right() - 12.0 - bw * 0.5, pill.center().y),
            egui::vec2(bw, 18.0),
        );
        ui.painter().rect_filled(badge, CornerRadius::same(9), RED);
        ui.painter().galley(
            badge.center() - galley.size() * 0.5,
            galley,
            egui::Color32::WHITE,
        );
    }
    resp.clicked()
}

fn nav_tile(
    ui: &mut egui::Ui,
    icon: NavIcon,
    label: &str,
    selected: bool,
    unread: usize,
    silent: bool,
) -> bool {
    let p = pal(ui);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(70.0, 58.0), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let id = ui.scope_id().with(("nav_item", label));
    let hover_t = ui.ctx().animate_bool(id.with("hover"), resp.hovered());
    let sel_t = ui.ctx().animate_bool(id.with("sel"), selected);
    let bg_t = hover_t.max(sel_t);
    if bg_t > 0.01 {
        let base_fill = lerp_color(p.hover_bg, p.selected_bg, sel_t);
        ui.painter().rect_filled(
            rect.shrink(3.0),
            CornerRadius::same(8),
            base_fill.gamma_multiply(bg_t),
        );
    }
    let color = lerp_color(p.muted, p.text, sel_t.max(hover_t * 0.75));
    let icon_center = rect.center() - egui::vec2(0.0, 8.0);
    let icon_rect = egui::Rect::from_center_size(icon_center, egui::vec2(20.0, 20.0));
    paint_nav_icon(ui, icon, icon_rect, color, unread, silent);
    let font_size = if label.len() > 9 { 9.5 } else { 11.0 };
    ui.painter().text(
        rect.center() + egui::vec2(0.0, 15.0),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(font_size),
        color,
    );
    resp.clicked()
}
