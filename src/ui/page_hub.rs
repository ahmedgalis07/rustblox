use eframe::egui::{self, RichText};
use crate::app::RustBlox;
use crate::theme::{card_frame, compact, pal, BLUE, GREEN, ORANGE, RED, ROBLOX_BLUE};
use crate::types::{Action, AvatarTab};
use crate::ui::widgets::*;

/// Inventory categories, in the order Roblox lists them.
const INVENTORY_TABS: [AvatarTab; 9] = [
    AvatarTab::Accessories,
    AvatarTab::Hair,
    AvatarTab::Faces,
    AvatarTab::Shirts,
    AvatarTab::Pants,
    AvatarTab::TShirts,
    AvatarTab::Layered,
    AvatarTab::BodyParts,
    AvatarTab::Animations,
];

impl RustBlox {
    pub fn page_inventory(&mut self, ui: &mut egui::Ui, acts: &mut Vec<Action>) {
        let p = pal(ui);
        page_title(ui, "Inventory");
        let tab = self.inventory_tab;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
            for t in INVENTORY_TABS {
                if chip(ui, t.label(), t == tab).clicked() {
                    acts.push(Action::SelectInventoryTab(t));
                }
            }
        });
        ui.add_space(16.0);

        let loading = self.inventory_loading.contains(&tab);
        if !self.inventory_items.contains_key(&tab) && !loading {
            if self.inventory_err.as_ref().is_some_and(|(t, _)| *t == tab) {
                // Keep the error visible below; don't retry every frame.
            } else {
                self.load_inventory(tab, false);
            }
        }
        if let Some((t, e)) = &self.inventory_err {
            if *t == tab {
                ui.colored_label(RED, format!("Could not load your inventory: {e}"));
                if ui.button("Try again").clicked() {
                    acts.push(Action::LoadInventory(tab, false));
                }
                ui.add_space(8.0);
            }
        }
        match self.inventory_items.get(&tab) {
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new("Loading items...").color(p.muted));
                });
            }
            Some(items) if items.is_empty() => {
                ui.label(
                    RichText::new(format!("You don't own any {} yet.", tab.label().to_lowercase()))
                        .size(14.0)
                        .color(p.muted),
                );
            }
            Some(items) => {
                tile_grid(ui, items, 150.0, |ui, a, w| {
                    let sub = if a.creator_name.is_empty() {
                        String::new()
                    } else {
                        format!("By {}", a.creator_name)
                    };
                    let thumb = (!a.thumb.is_empty()).then_some(&a.thumb);
                    if item_tile(ui, thumb, w, &a.name, &sub, "", a.creator_verified)
                        .on_hover_text("Open on roblox.com")
                        .clicked()
                    {
                        acts.push(Action::OpenUrl(format!("https://www.roblox.com/catalog/{}", a.id)));
                    }
                });
                let has_more = self.inventory_cursors.get(&tab).is_some_and(|c| c.is_some());
                if has_more {
                    ui.add_space(16.0);
                    ui.vertical_centered(|ui| {
                        if loading {
                            ui.spinner();
                        } else if chip(ui, "Load more", false).clicked() {
                            acts.push(Action::LoadInventory(tab, true));
                        }
                    });
                }
            }
        }
        ui.add_space(24.0);
    }

    pub fn page_communities(&mut self, ui: &mut egui::Ui, acts: &mut Vec<Action>) {
        let p = pal(ui);
        ui.horizontal(|ui| {
            page_title(ui, "Communities");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if chip(ui, "Find communities", false)
                    .on_hover_text("Search communities on roblox.com")
                    .clicked()
                {
                    acts.push(Action::OpenUrl("https://www.roblox.com/communities/search".to_string()));
                }
                if self.communities.is_some()
                    && !self.communities_loading
                    && chip(ui, "Refresh", false).clicked()
                {
                    acts.push(Action::LoadCommunities);
                }
            });
        });
        if self.communities.is_none() && !self.communities_loading {
            self.load_communities();
        }
        match &self.communities {
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new("Loading your communities...").color(p.muted));
                });
            }
            Some(Err(e)) => {
                ui.colored_label(RED, format!("Could not load communities: {e}"));
                if ui.button("Try again").clicked() {
                    acts.push(Action::LoadCommunities);
                }
            }
            Some(Ok(list)) if list.is_empty() => {
                ui.label(
                    RichText::new("You haven't joined any communities yet.")
                        .size(14.0)
                        .color(p.muted),
                );
            }
            Some(Ok(list)) => {
                ui.label(
                    RichText::new(format!("{} communities", list.len()))
                        .size(13.0)
                        .color(p.muted),
                );
                ui.add_space(10.0);
                tile_grid(ui, list, 150.0, |ui, c, w| {
                    let icon = (!c.icon.is_empty()).then_some(&c.icon);
                    let members = format!("{} Members", compact(c.members));
                    if item_tile(ui, icon, w, &c.name, &members, &c.role, c.verified)
                        .on_hover_text("Open on roblox.com")
                        .clicked()
                    {
                        acts.push(Action::OpenUrl(format!(
                            "https://www.roblox.com/communities/{}",
                            c.id
                        )));
                    }
                });
            }
        }
        ui.add_space(24.0);
    }

    pub fn page_messages(&mut self, ui: &mut egui::Ui, acts: &mut Vec<Action>) {
        let p = pal(ui);
        page_title(ui, "Messages");
        card_frame(ui, 16).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("Chat with friends")
                            .font(egui::FontId::new(16.0, egui::FontFamily::Name("Bold".into()))),
                    );
                    ui.label(
                        RichText::new(
                            "Roblox replaced inbox messages with its chat, which runs on roblox.com.",
                        )
                        .size(13.0)
                        .color(p.muted),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let btn = egui::Button::new(
                        RichText::new("Open chat")
                            .font(egui::FontId::new(14.0, egui::FontFamily::Name("Bold".into())))
                            .color(egui::Color32::WHITE),
                    )
                    .fill(ROBLOX_BLUE)
                    .corner_radius(8)
                    .min_size(egui::vec2(110.0, 34.0));
                    if ui.add(btn).on_hover_text("Opens Roblox chat in your browser").clicked() {
                        acts.push(Action::OpenUrl("https://www.roblox.com/home".to_string()));
                    }
                });
            });
        });

        ui.add_space(18.0);
        let online: Vec<_> = self.friends.iter().filter(|f| f.presence > 0).collect();
        ui.label(
            RichText::new(format!("Online now ({})", online.len()))
                .font(section_title_font()),
        );
        ui.add_space(8.0);
        if online.is_empty() {
            ui.label(RichText::new("None of your friends are online right now.").color(p.muted));
        }
        for f in online {
            let w = ui.available_width();
            let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 60.0), egui::Sense::click());
            if resp.hovered() {
                ui.painter().rect_filled(rect, 8.0, p.hover_bg);
            }
            let mut row = ui.new_child(egui::UiBuilder::new().max_rect(rect.shrink2(egui::vec2(10.0, 8.0))));
            row.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                let r = thumb_styled(ui, Some(&f.headshot), egui::vec2(44.0, 44.0), 22, false);
                let dot = match f.presence {
                    2 => GREEN,
                    3 => ORANGE,
                    _ => BLUE,
                };
                let c = r.rect.right_bottom() - egui::vec2(6.0, 6.0);
                ui.painter().circle_filled(c, 7.0, p.bg);
                ui.painter().circle_filled(c, 5.0, dot);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    let name = if f.display.is_empty() { &f.name } else { &f.display };
                    ui.label(
                        RichText::new(name)
                            .font(egui::FontId::new(15.0, egui::FontFamily::Name("Bold".into()))),
                    );
                    let status = match f.presence {
                        2 if !f.location.is_empty() => format!("Playing {}", f.location),
                        2 => "In a game".to_string(),
                        3 => "In Studio".to_string(),
                        _ => "Online".to_string(),
                    };
                    ui.label(RichText::new(status).size(12.5).color(p.muted));
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(pid) = f.place_id {
                        if chip(ui, "Join", false).clicked() {
                            acts.push(Action::JoinPlace(pid));
                        }
                    }
                });
            });
            if resp.clicked() {
                acts.push(Action::OpenFriend(f.clone()));
            }
        }
        ui.add_space(24.0);
    }
}
