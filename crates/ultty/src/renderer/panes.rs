//! Multi-pane rendering.
//!
//! Handles rendering multiple terminal panes in split-view layout,
//! including per-pane backgrounds, text, borders, and the shared
//! tab bar / vim indicator / shortcuts overlay.

use super::native_render::{scissor_for, PaneBounds};
use super::{OverlayState, PaneDraw, PaneInfo, Renderer, Rgba, Vertex};
#[cfg(test)]
use crate::grid::Terminal;
use wgpu::util::DeviceExt;

impl Renderer {
    /// Draw multiple terminal panes into `view`, without presenting the
    /// frame.
    pub fn render_panes(
        &mut self,
        view: &wgpu::TextureView,
        panes: &[PaneDraw<'_>],
        overlay: &OverlayState,
    ) {
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("panes_render_encoder"),
            });

        self.encode_panes(&mut encoder, view, panes, overlay);

        self.queue.submit(std::iter::once(encoder.finish()));
    }

    /// Record the whole multi-pane frame (clear, chrome, panes, borders,
    /// overlays) into `encoder`, drawing onto `view`. The window and the
    /// screenshot path both draw through this, so they stay pixel-identical.
    ///
    /// A pane with a bound full-scene session shows the scene in place of
    /// its grid text, in its own rectangle and clipped to it by a scissor
    /// rectangle (so widget content stays inside too), under its border
    /// (ADR 0025 §3). Each such pane is one vertex batch; the batches are
    /// cached like the one-pane frame's until a session changes or a pane
    /// moves.
    pub(super) fn encode_panes(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        panes: &[PaneDraw<'_>],
        overlay: &OverlayState,
    ) {
        let live_resources: std::collections::HashSet<_> = panes
            .iter()
            .flat_map(|pane| pane.sessions.iter())
            .flat_map(|session| {
                session
                    .scene()
                    .iter_all()
                    .map(move |region| (session.session_id(), region.id))
            })
            .collect();
        self.retain_native_images(&live_resources);
        self.tab_bar_height = overlay
            .tab_bar
            .map_or(crate::tabs::TERMINAL_TOP_PADDING, |tb| tb.content_top());
        self.text_renderer.begin_frame();
        self.bg_caches.truncate(panes.len().max(1));
        self.prepare_tab_bar(overlay.tab_bar);

        let linear_bg = self.color_scheme.background.to_linear();
        {
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("clear_and_chrome_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: linear_bg.r as f64 * self.opacity as f64,
                            g: linear_bg.g as f64 * self.opacity as f64,
                            b: linear_bg.b as f64 * self.opacity as f64,
                            a: self.opacity as f64,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });

            if !self.tab_bar_cache.bg_buffers().is_empty() {
                rp.set_pipeline(self.bg_pipeline.pipeline());
                rp.set_bind_group(0, &self.uniform_bind_group, &[]);
                self.tab_bar_cache.bg_buffers().draw(&mut rp);
            }
            if !self.tab_bar_cache.title_buffers().is_empty() {
                rp.set_pipeline(self.text_renderer.pipeline());
                rp.set_bind_group(0, &self.uniform_bind_group, &[]);
                rp.set_bind_group(1, self.text_renderer.atlas_bind_group(), &[]);
                self.tab_bar_cache.title_buffers().draw(&mut rp);
            }
        }

        // Full scenes bound to panes, each with the rectangle it is drawn
        // in; the cache is reused while none changed and none moved.
        let tab_bar_height = self.tab_bar_height;
        let pane_bounds = move |pane: &PaneInfo| -> PaneBounds {
            let y = pane.y + tab_bar_height;
            (pane.x, y, pane.x + pane.width, y + pane.height)
        };
        let native_panes: Vec<(u64, PaneBounds)> = panes
            .iter()
            .flat_map(|pane| {
                let bounds = pane_bounds(&pane.info);
                pane.sessions
                    .iter()
                    .filter(|session| session.is_full_scene())
                    .map(move |session| (session.session_id(), bounds))
            })
            .collect();
        // Inline surfaces are drawn on top of the grid for their owning pane.
        // Rebuild while any exist until their pane geometry joins the cache key.
        let has_inline = panes.iter().any(|pane| {
            !pane.sessions.iter().any(|s| s.is_full_scene())
                && !self
                    .visible_surfaces(pane.terminal, &pane.sessions)
                    .is_empty()
        });
        let any_dirty = has_inline
            || panes
                .iter()
                .flat_map(|pane| pane.sessions.iter())
                .any(|session| session.is_render_dirty());
        let native_cached =
            !native_panes.is_empty() && self.native_cache_valid(any_dirty, &[], &native_panes);
        if (!native_panes.is_empty() && !native_cached) || has_inline {
            self.clear_cached_native_buffers();
        }
        let surface = self.surface_size();

        for (pane_idx, pane) in panes.iter().enumerate() {
            let terminal = pane.terminal;
            let info = &pane.info;
            self.pane_offset_x = info.x;
            self.pane_offset_y = info.y + self.tab_bar_height;
            let cursor_blink_visible =
                pane_cursor_blink_visible(overlay.cursor_blink_visible, info.is_focused);

            let scenes: Vec<_> = pane
                .sessions
                .iter()
                .copied()
                .filter(|session| session.is_full_scene())
                .collect();

            if scenes.is_empty() {
                if let Some(scissor) = scissor_for(pane_bounds(info), surface) {
                    self.render_images(
                        encoder,
                        view,
                        terminal,
                        (self.pane_offset_x, self.pane_offset_y),
                        Some(scissor),
                        super::image::ImageLayer::BelowBackgrounds,
                    );
                }
            }

            let show_cursor = super::cursor_shown(terminal, cursor_blink_visible);
            self.prepare_bg_slot(
                pane_idx,
                "pane_bg_buffers",
                true,
                (self.pane_offset_x, self.pane_offset_y),
                false,
                true,
                terminal,
                show_cursor,
            );

            if scenes.is_empty() {
                let scheme = self
                    .color_scheme
                    .for_terminal(terminal.palette(), terminal.modes().reverse_video);
                let text_draw = self.text_renderer.prepare_with_offset(
                    terminal,
                    &scheme,
                    self.cell_width,
                    self.cell_height,
                    self.pane_offset_x,
                    self.pane_offset_y,
                    cursor_blink_visible,
                );
                let has_below_text =
                    self.has_images_in(terminal, super::image::ImageLayer::BelowText);

                if !has_below_text {
                    if !self.bg_caches[pane_idx].buffers().is_empty() || text_draw.is_some() {
                        let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("pane_bg_and_text_pass"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view,
                                resolve_target: None,
                                depth_slice: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Load,
                                    store: wgpu::StoreOp::Store,
                                },
                            })],
                            depth_stencil_attachment: None,
                            timestamp_writes: None,
                            occlusion_query_set: None,
                            multiview_mask: None,
                        });
                        if !self.bg_caches[pane_idx].buffers().is_empty() {
                            rp.set_pipeline(self.bg_pipeline.pipeline());
                            rp.set_bind_group(0, &self.uniform_bind_group, &[]);
                            self.bg_caches[pane_idx].buffers().draw(&mut rp);
                        }
                        if let Some((slot, quads)) = text_draw {
                            self.text_renderer.draw_prepared(
                                &mut rp,
                                slot,
                                quads,
                                &self.uniform_bind_group,
                            );
                        }
                    }
                } else {
                    if !self.bg_caches[pane_idx].buffers().is_empty() {
                        let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("pane_bg_pass"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view,
                                resolve_target: None,
                                depth_slice: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Load,
                                    store: wgpu::StoreOp::Store,
                                },
                            })],
                            depth_stencil_attachment: None,
                            timestamp_writes: None,
                            occlusion_query_set: None,
                            multiview_mask: None,
                        });
                        rp.set_pipeline(self.bg_pipeline.pipeline());
                        rp.set_bind_group(0, &self.uniform_bind_group, &[]);
                        self.bg_caches[pane_idx].buffers().draw(&mut rp);
                    }
                    if let Some(scissor) = scissor_for(pane_bounds(info), surface) {
                        self.render_images(
                            encoder,
                            view,
                            terminal,
                            (self.pane_offset_x, self.pane_offset_y),
                            Some(scissor),
                            super::image::ImageLayer::BelowText,
                        );
                    }
                    if let Some((slot, quads)) = text_draw {
                        let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("pane_text_pass"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view,
                                resolve_target: None,
                                depth_slice: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Load,
                                    store: wgpu::StoreOp::Store,
                                },
                            })],
                            depth_stencil_attachment: None,
                            timestamp_writes: None,
                            occlusion_query_set: None,
                            multiview_mask: None,
                        });
                        self.text_renderer.draw_prepared(
                            &mut rp,
                            slot,
                            quads,
                            &self.uniform_bind_group,
                        );
                    }
                }
                if info.is_focused {
                    if let Some(search_bar) = overlay.search_bar {
                        let (matches, current_match) = search_bar.matches();
                        if search_bar.is_open() && !matches.is_empty() {
                            let dims = terminal.grid().dimensions();
                            let mut hl_v = Vec::new();
                            let mut hl_i = Vec::new();
                            self.emit_search_matches(
                                &mut hl_v,
                                &mut hl_i,
                                matches,
                                current_match,
                                terminal.buffer().top_row(),
                                dims.rows as usize,
                                dims.cols,
                                true,
                            );
                            if !hl_v.is_empty() {
                                let vb = self.device.create_buffer_init(
                                    &wgpu::util::BufferInitDescriptor {
                                        label: Some("pane_search_hl_vb"),
                                        contents: bytemuck::cast_slice(&hl_v),
                                        usage: wgpu::BufferUsages::VERTEX,
                                    },
                                );
                                let ib = self.device.create_buffer_init(
                                    &wgpu::util::BufferInitDescriptor {
                                        label: Some("pane_search_hl_ib"),
                                        contents: bytemuck::cast_slice(&hl_i),
                                        usage: wgpu::BufferUsages::INDEX,
                                    },
                                );
                                let mut rp =
                                    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                                        label: Some("pane_search_hl_pass"),
                                        color_attachments: &[Some(
                                            wgpu::RenderPassColorAttachment {
                                                view,
                                                resolve_target: None,
                                                depth_slice: None,
                                                ops: wgpu::Operations {
                                                    load: wgpu::LoadOp::Load,
                                                    store: wgpu::StoreOp::Store,
                                                },
                                            },
                                        )],
                                        depth_stencil_attachment: None,
                                        timestamp_writes: None,
                                        occlusion_query_set: None,
                                        multiview_mask: None,
                                    });
                                rp.set_pipeline(self.bg_pipeline.pipeline());
                                rp.set_bind_group(0, &self.uniform_bind_group, &[]);
                                rp.set_vertex_buffer(0, vb.slice(..));
                                rp.set_index_buffer(ib.slice(..), wgpu::IndexFormat::Uint32);
                                rp.draw_indexed(0..hl_i.len() as u32, 0, 0..1);
                            }
                        }
                    }
                }
                if let Some(scissor) = scissor_for(pane_bounds(info), surface) {
                    self.render_images(
                        encoder,
                        view,
                        terminal,
                        (self.pane_offset_x, self.pane_offset_y),
                        Some(scissor),
                        super::image::ImageLayer::AboveText,
                    );
                }
                let bounds = pane_bounds(info);
                let mut surfaces = self.visible_surfaces(terminal, &pane.sessions);
                for (_, origin) in &mut surfaces {
                    origin.top += info.y;
                }
                for session in &pane.sessions {
                    let origins: Vec<_> = surfaces
                        .iter()
                        .filter(|(id, _)| *id == session.session_id())
                        .map(|(_, origin)| *origin)
                        .collect();
                    if !origins.is_empty() {
                        self.render_native_surfaces(encoder, view, *session, &origins, bounds);
                    }
                }
            } else {
                if !self.bg_caches[pane_idx].buffers().is_empty() {
                    let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("pane_bg_pass"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view,
                            resolve_target: None,
                            depth_slice: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Load,
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    rp.set_pipeline(self.bg_pipeline.pipeline());
                    rp.set_bind_group(0, &self.uniform_bind_group, &[]);
                    self.bg_caches[pane_idx].buffers().draw(&mut rp);
                }
                if !native_cached {
                    let bounds = pane_bounds(info);
                    let origin = (bounds.0, bounds.1);
                    let regions: usize = scenes
                        .iter()
                        .map(|session| session.scene().iter_depth_first().count())
                        .sum();
                    let mut native = self.native_vertices_for(regions);
                    for session in scenes {
                        self.build_native_session_vertices(
                            session,
                            origin,
                            Some(bounds),
                            (!pane.selection.is_empty()).then_some(pane.selection.as_slice()),
                            0,
                            &mut native,
                        );
                    }
                    if let Some(scissor) = scissor_for(bounds, surface) {
                        self.draw_native_vertices(encoder, view, native, Some(scissor));
                    }
                }
            }
        }

        if native_cached {
            self.draw_cached_native_buffers(encoder, view);
        } else if !native_panes.is_empty() {
            self.retain_native_geometry(native_panes.iter().map(|(id, _)| *id));
            self.cached_native_surfaces.clear();
            self.cached_native_panes = native_panes;
        }

        let mut all_border_v = Vec::with_capacity(panes.len() * 20);
        let mut all_border_i = Vec::with_capacity(panes.len() * 30);
        for pane in panes {
            let info = &pane.info;
            let (border_color, border_width, accent_pill) = if info.control_input_active {
                (
                    Self::CONTROL_INPUT_BORDER_COLOR,
                    Self::CONTROL_INPUT_BORDER_WIDTH,
                    true,
                )
            } else if info.is_focused {
                (Rgba::new(0.3, 0.5, 0.8, 1.0), 2.0, false)
            } else {
                (Rgba::new(0.3, 0.3, 0.3, 1.0), 2.0, false)
            };
            let (bv, bi) = self.build_pane_border_vertices_with_width(
                info,
                border_color,
                border_width,
                accent_pill,
            );
            let base = all_border_v.len() as u32;
            all_border_v.extend(bv);
            all_border_i.extend(bi.into_iter().map(|idx| idx + base));
        }
        if !all_border_v.is_empty() {
            self.pane_border_buffers.upload(
                &self.device,
                &self.queue,
                "pane_border_buffers",
                &all_border_v,
                &all_border_i,
            );
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("pane_border_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });

            rp.set_pipeline(self.bg_pipeline.pipeline());
            rp.set_bind_group(0, &self.uniform_bind_group, &[]);
            self.pane_border_buffers.draw(&mut rp);
        }

        // Reset pane offset
        self.pane_offset_x = 0.0;
        self.pane_offset_y = 0.0;

        self.render_copy_mode_indicator(encoder, view, overlay);

        if let Some(preedit) = overlay.ime_preedit {
            self.render_ime_preedit(encoder, view, preedit);
        }

        self.render_modal_overlays(encoder, view, overlay);
    }

    /// Draw the copy-mode status line (mode, search prompt, `[n/m]`) over
    /// the frame. Windows and screenshots both draw it here.
    pub(super) fn render_copy_mode_indicator(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        overlay: &OverlayState,
    ) {
        // Render vim mode indicator if in copy mode
        if let Some(copy_mode) = overlay.copy_mode {
            if copy_mode.is_active() {
                let (indicator_vertices, indicator_indices) =
                    self.build_vim_mode_indicator_vertices(copy_mode);
                if !indicator_vertices.is_empty() {
                    // Render background quads
                    let bg_vertices: Vec<_> = indicator_vertices.iter().take(4).cloned().collect();
                    let bg_indices: Vec<u32> = vec![0, 1, 2, 0, 2, 3];

                    let indicator_bg_vb =
                        self.device
                            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                                label: Some("indicator_bg_vb"),
                                contents: bytemuck::cast_slice(&bg_vertices),
                                usage: wgpu::BufferUsages::VERTEX,
                            });
                    let indicator_bg_ib =
                        self.device
                            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                                label: Some("indicator_bg_ib"),
                                contents: bytemuck::cast_slice(&bg_indices),
                                usage: wgpu::BufferUsages::INDEX,
                            });

                    let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("indicator_bg_pass"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view,
                            resolve_target: None,
                            depth_slice: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Load,
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });

                    rp.set_pipeline(self.bg_pipeline.pipeline());
                    rp.set_bind_group(0, &self.uniform_bind_group, &[]);
                    rp.set_vertex_buffer(0, indicator_bg_vb.slice(..));
                    rp.set_index_buffer(indicator_bg_ib.slice(..), wgpu::IndexFormat::Uint32);
                    rp.draw_indexed(0..bg_indices.len() as u32, 0, 0..1);
                }

                // Render text vertices
                if indicator_vertices.len() > 4 {
                    let text_vertices: Vec<_> = indicator_vertices.into_iter().skip(4).collect();
                    let text_indices: Vec<u32> = indicator_indices
                        .into_iter()
                        .filter(|i| *i >= 4)
                        .map(|i| i - 4)
                        .collect();

                    if !text_vertices.is_empty() {
                        let indicator_text_vb =
                            self.device
                                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                                    label: Some("indicator_text_vb"),
                                    contents: bytemuck::cast_slice(&text_vertices),
                                    usage: wgpu::BufferUsages::VERTEX,
                                });
                        let indicator_text_ib =
                            self.device
                                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                                    label: Some("indicator_text_ib"),
                                    contents: bytemuck::cast_slice(&text_indices),
                                    usage: wgpu::BufferUsages::INDEX,
                                });

                        let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("indicator_text_pass"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view,
                                resolve_target: None,
                                depth_slice: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Load,
                                    store: wgpu::StoreOp::Store,
                                },
                            })],
                            depth_stencil_attachment: None,
                            timestamp_writes: None,
                            occlusion_query_set: None,
                            multiview_mask: None,
                        });

                        rp.set_pipeline(self.text_renderer.pipeline());
                        rp.set_bind_group(0, &self.uniform_bind_group, &[]);
                        rp.set_bind_group(1, self.text_renderer.atlas_bind_group(), &[]);
                        rp.set_vertex_buffer(0, indicator_text_vb.slice(..));
                        rp.set_index_buffer(indicator_text_ib.slice(..), wgpu::IndexFormat::Uint32);
                        rp.draw_indexed(0..text_indices.len() as u32, 0, 0..1);
                    }
                }
            }
        }
    }

    /// Emit a quad with pane offset.
    pub(super) fn emit_quad_with_offset(
        &self,
        vertices: &mut Vec<Vertex>,
        indices: &mut Vec<u32>,
        start_col: u16,
        end_col: u16,
        row: u16,
        color: Rgba,
    ) {
        let x0 = (start_col as f32 * self.cell_width + self.pane_offset_x).round();
        let x1 = (end_col as f32 * self.cell_width + self.pane_offset_x).round();
        let y0 = (row as f32 * self.cell_height + self.pane_offset_y).round();
        let y1 = (y0 + self.cell_height).round();

        let base_idx = vertices.len() as u32;
        let color_arr = color.to_array();

        vertices.push(Vertex {
            position: [x0, y0],
            tex_coord: [0.0, 0.0],
            color: color_arr,
            is_color: 0,
        });
        vertices.push(Vertex {
            position: [x1, y0],
            tex_coord: [1.0, 0.0],
            color: color_arr,
            is_color: 0,
        });
        vertices.push(Vertex {
            position: [x1, y1],
            tex_coord: [1.0, 1.0],
            color: color_arr,
            is_color: 0,
        });
        vertices.push(Vertex {
            position: [x0, y1],
            tex_coord: [0.0, 1.0],
            color: color_arr,
            is_color: 0,
        });

        indices.push(base_idx);
        indices.push(base_idx + 1);
        indices.push(base_idx + 2);
        indices.push(base_idx);
        indices.push(base_idx + 2);
        indices.push(base_idx + 3);
    }

    /// Build pane border vertices.
    #[allow(dead_code)]
    pub(super) fn build_pane_border_vertices(
        &self,
        pane: &PaneInfo,
        color: Rgba,
    ) -> (Vec<Vertex>, Vec<u32>) {
        self.build_pane_border_vertices_with_width(pane, color, 2.0, false)
    }

    pub(super) fn build_pane_border_vertices_with_width(
        &self,
        pane: &PaneInfo,
        color: Rgba,
        border_width: f32,
        accent_pill: bool,
    ) -> (Vec<Vertex>, Vec<u32>) {
        let mut vertices = Vec::new();
        let mut indices = Vec::new();

        let x = pane.x.round();
        let y = (pane.y + self.tab_bar_height).round();
        let w = pane.width.round();
        let h = pane.height.round();

        self.emit_rect(&mut vertices, &mut indices, x, y, w, border_width, color);
        self.emit_rect(
            &mut vertices,
            &mut indices,
            x,
            y + h - border_width,
            w,
            border_width,
            color,
        );
        self.emit_rect(&mut vertices, &mut indices, x, y, border_width, h, color);
        self.emit_rect(
            &mut vertices,
            &mut indices,
            x + w - border_width,
            y,
            border_width,
            h,
            color,
        );
        if accent_pill {
            let pill_w = 24.0f32.min((w - border_width * 2.0).max(0.0));
            let pill_h = 4.0f32.min((h - border_width * 2.0).max(0.0));
            if pill_w > 0.0 && pill_h > 0.0 {
                self.emit_rect(
                    &mut vertices,
                    &mut indices,
                    x + w - border_width - pill_w,
                    y + border_width,
                    pill_w,
                    pill_h,
                    color,
                );
            }
        }

        (vertices, indices)
    }
}

/// Whether a pane's blinking cursor is lit this frame: only the focused pane
/// blinks; the others hold their cursor steady.
fn pane_cursor_blink_visible(blink_phase_visible: bool, pane_focused: bool) -> bool {
    blink_phase_visible || !pane_focused
}

#[cfg(test)]
mod tests {
    use super::pane_cursor_blink_visible;

    #[test]
    fn only_the_focused_pane_blinks() {
        assert!(pane_cursor_blink_visible(true, true));
        assert!(!pane_cursor_blink_visible(false, true));
        assert!(pane_cursor_blink_visible(true, false));
        assert!(pane_cursor_blink_visible(false, false));
    }
}

#[cfg(test)]
mod image_tests {
    use super::*;
    use crate::grid::{Dimensions, TerminalHandler};
    use crate::protocol::ansi::AnsiParser;

    /// A terminal showing a red sixel three cells wide at its top-left.
    fn terminal_with_image(image: bool) -> Terminal {
        let mut terminal = Terminal::new(Dimensions::new(10, 4));
        if image {
            // 24 x 12 pixels in a red palette entry: three 8-pixel cells
            // by one 16-pixel cell, two sixel bands.
            let sixel = b"\x1bPq#0;2;100;0;0#0!24~-!24~\x1b\\";
            let mut parser = AnsiParser::new();
            let mut handler = TerminalHandler::new(&mut terminal);
            parser.feed(sixel, |action| handler.handle(action));
        }
        terminal
    }

    fn pixel(png_bytes: &[u8], x: u32, y: u32) -> [u8; 4] {
        let decoder = png::Decoder::new(png_bytes);
        let mut reader = decoder.read_info().expect("png header");
        let mut buf = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).expect("png frame");
        let channels = info.color_type.samples();
        let at = (y as usize * info.width as usize + x as usize) * channels;
        [buf[at], buf[at + 1], buf[at + 2], buf[at + 3]]
    }

    #[test]
    fn a_scrolled_back_pane_shows_no_cursor() {
        let Ok(mut renderer) = pollster::block_on(Renderer::new_headless(400, 200)) else {
            eprintln!("no GPU adapter; skipped");
            return;
        };
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("panes.png");
        let mut frame = |cursor: &[u8], scrolled_back: usize| {
            let mut terminal = Terminal::new(Dimensions::new(10, 4));
            let mut parser = AnsiParser::new();
            let mut handler = TerminalHandler::new(&mut terminal);
            for bytes in [b"one\r\n".repeat(10).as_slice(), cursor] {
                parser.feed(bytes, |action| handler.handle(action));
            }
            terminal.buffer_mut().scroll_up(scrolled_back);
            let pane = PaneDraw {
                selection: Vec::new(),
                terminal: &terminal,
                info: PaneInfo::new(0.0, 0.0, 400.0, 200.0, true),
                sessions: Vec::new(),
            };
            let overlay = OverlayState {
                cursor_blink_visible: true,
                ..Default::default()
            };
            renderer
                .capture_panes_screenshot(&[pane], &overlay, &path)
                .expect("screenshot");
            std::fs::read(&path).expect("png")
        };
        let (shown, hidden) = (b"\x1b[?25h", b"\x1b[?25l");
        assert!(frame(shown, 0) != frame(hidden, 0), "at the bottom");
        assert!(frame(shown, 3) == frame(hidden, 3), "scrolled back");
    }

    #[test]
    fn panes_draw_their_images_clipped_to_the_pane() {
        let Ok(mut renderer) = pollster::block_on(Renderer::new_headless(400, 200)) else {
            eprintln!("no GPU adapter; skipped");
            return;
        };
        let with_image = terminal_with_image(true);
        let without = terminal_with_image(false);
        let panes = [
            PaneDraw {
                selection: Vec::new(),
                terminal: &without,
                info: PaneInfo::new(0.0, 0.0, 190.0, 200.0, true),
                sessions: Vec::new(),
            },
            PaneDraw {
                selection: Vec::new(),
                terminal: &with_image,
                info: PaneInfo::new(200.0, 0.0, 190.0, 200.0, false),
                sessions: Vec::new(),
            },
        ];
        let dir = std::env::temp_dir().join(format!("ultty-pane-image-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("panes.png");
        renderer
            .capture_panes_screenshot(&panes, &OverlayState::default(), &path)
            .expect("screenshot");
        let png_bytes = std::fs::read(&path).expect("png");
        let _ = std::fs::remove_dir_all(&dir);

        let (cell_w, cell_h) = renderer.cell_dimensions();
        let top = renderer.tab_bar_height();
        let (x, y) = (1.5 * cell_w, top + 0.5 * cell_h);
        let in_pane_with_image = pixel(&png_bytes, (200.0 + x) as u32, y as u32);
        let in_pane_without = pixel(&png_bytes, x as u32, y as u32);
        assert!(
            in_pane_with_image[0] > 200 && in_pane_with_image[1] < 60 && in_pane_with_image[2] < 60,
            "expected red inside the image, got {in_pane_with_image:?}"
        );
        assert!(
            in_pane_without[0] < 100,
            "no image in the first pane, got {in_pane_without:?}"
        );
    }

    #[test]
    fn pane_info_control_input_indicator_defaults_false_and_sets_flag() {
        let normal = PaneInfo::new(0.0, 0.0, 400.0, 300.0, true);
        assert!(!normal.control_input_active);

        let highlighted = normal.with_control_input_active(true);
        assert!(highlighted.control_input_active);
        assert_eq!(highlighted.width, 400.0);
        assert!(highlighted.is_focused);

        let full = PaneInfo::full_screen(800.0, 600.0);
        assert!(!full.control_input_active);
    }
}
