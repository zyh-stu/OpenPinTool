//! XDG Desktop Portal 需要的最小 Wayland 父表面。
//!
//! GNOME 会把 portal 请求关联到调用方的窗口，好让授权对话框挂在应用下面。
//! 一个不映射、没有 buffer 的 `xdg_toplevel` 就够：它在屏幕上不绘制任何内容，
//! 只用于通过 xdg-foreign 导出一个窗口句柄。

use anyhow::{Context, Result};
use wayland_client::protocol::{wl_compositor, wl_registry, wl_surface};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

/// 保持协议对象存活的最小集合：字段本身不读取，但提前 drop 会销毁
/// `wl_surface`，导出的句柄就失效了。
pub struct ParentSurface {
    #[allow(dead_code)]
    connection: Connection,
    #[allow(dead_code)]
    queue: EventQueue<State>,
    surface: wl_surface::WlSurface,
    #[allow(dead_code)]
    xdg_surface: xdg_surface::XdgSurface,
    #[allow(dead_code)]
    toplevel: xdg_toplevel::XdgToplevel,
    #[allow(dead_code)]
    wm_base: xdg_wm_base::XdgWmBase,
    #[allow(dead_code)]
    compositor: wl_compositor::WlCompositor,
}

pub struct State;

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_registry::WlRegistry, wayland_client::globals::GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &wayland_client::globals::GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_compositor::WlCompositor, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_compositor::WlCompositor,
        _: wl_compositor::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_surface::WlSurface,
        _: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for State {
    fn event(
        _: &mut Self,
        wm: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for State {
    fn event(
        _: &mut Self,
        xdg: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg.ack_configure(serial);
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for State {
    fn event(
        _: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        _: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl ParentSurface {
    pub fn create() -> Result<Self> {
        let connection = Connection::connect_to_env().context("无法连接 Wayland")?;
        let (globals, mut queue) =
            wayland_client::globals::registry_queue_init::<State>(&connection)
                .context("无法读取 Wayland registry")?;
        let qh = queue.handle();
        let compositor = globals
            .bind::<wl_compositor::WlCompositor, _, _>(&qh, 4..=6, ())
            .context("合成器不支持 wl_compositor")?;
        let wm_base = globals
            .bind::<xdg_wm_base::XdgWmBase, _, _>(&qh, 1..=6, ())
            .context("合成器不支持 xdg_wm_base")?;

        let surface = compositor.create_surface(&qh, ());
        let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg_surface.get_toplevel(&qh, ());
        toplevel.set_app_id("pin-tool".into());
        toplevel.set_title("pin-tool".into());
        surface.commit();

        let mut state = State;
        // 失败必须上报：吞掉错误会返回一个看似可用、实际没有 surface 的父窗口，
        // 调用方也就失去了“回退到无 parent 请求”的依据。
        queue
            .roundtrip(&mut state)
            .context("Wayland registry roundtrip 失败")?;
        queue
            .roundtrip(&mut state)
            .context("Wayland surface roundtrip 失败")?;

        Ok(Self {
            connection,
            queue,
            surface,
            xdg_surface,
            toplevel,
            wm_base,
            compositor,
        })
    }

    /// 通过 `xdg-foreign` 导出表面，并包装成 portal 需要的窗口标识。
    pub async fn identifier(&self) -> Option<ashpd::WindowIdentifier> {
        ashpd::WindowIdentifier::from_wayland(&self.surface).await
    }
}
