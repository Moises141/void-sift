//! Decides which `window.open` requests may become a sign-in popup, and how
//! popup overlays are sized and placed.
//!
//! Matching looks only at the real host and path, so a provider name placed in
//! a query string or a look-alike domain does not qualify.

/// Shield, hooks, and layout use this ID. It is distinct from Peek's `sift-peek`.
pub const POPUP_ID: &str = "sift-popup";

pub const DEFAULT_SIGN_IN_WIDTH: f64 = 480.0;
pub const DEFAULT_SIGN_IN_HEIGHT: f64 = 640.0;
pub const DEFAULT_EXTENSION_WIDTH: f64 = 380.0;
pub const DEFAULT_EXTENSION_HEIGHT: f64 = 560.0;

const MIN_POPUP_WIDTH: f64 = 240.0;
const MIN_POPUP_HEIGHT: f64 = 240.0;
const MAX_POPUP_WIDTH: f64 = 1200.0;
const MAX_POPUP_HEIGHT: f64 = 1000.0;

pub fn is_sign_in_popup(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    // Drop any "user@" prefix, then the port.
    let host = authority.rsplit('@').next().unwrap_or("");
    let host = host.split(':').next().unwrap_or("").to_ascii_lowercase();
    let path_end = tail.find(['?', '#']).unwrap_or(tail.len());
    let path = tail[..path_end].to_ascii_lowercase();

    match host.as_str() {
        "accounts.google.com" | "accounts.youtube.com" | "login.microsoftonline.com"
        | "login.live.com" | "appleid.apple.com" => true,
        "github.com" if path == "/login" || path.starts_with("/login/") => true,
        // Company and third-party sign-in servers.
        _ => path.split('/').any(|part| part == "oauth" || part == "oauth2"),
    }
}

/// Uses the size from `window.open` when the page asked for one, otherwise the fallback.
pub fn clamp_popup_size(
    width: Option<f64>,
    height: Option<f64>,
    fallback_w: f64,
    fallback_h: f64,
) -> (f64, f64) {
    let w = width
        .filter(|v| v.is_finite() && *v >= 120.0)
        .unwrap_or(fallback_w)
        .clamp(MIN_POPUP_WIDTH, MAX_POPUP_WIDTH);
    let h = height
        .filter(|v| v.is_finite() && *v >= 120.0)
        .unwrap_or(fallback_h)
        .clamp(MIN_POPUP_HEIGHT, MAX_POPUP_HEIGHT);
    (w, h)
}

/// Places a popup over the page card. Requested coordinates are treated as
/// offsets inside the main window and then kept on the card.
pub fn place_popup(
    card: (f64, f64, f64, f64),
    size: (f64, f64),
    requested: Option<(f64, f64)>,
) -> (f64, f64, f64, f64) {
    let (cx, cy, cw, ch) = card;
    let w = size.0.min(cw.max(MIN_POPUP_WIDTH));
    let h = size.1.min(ch.max(MIN_POPUP_HEIGHT));
    let (mut x, mut y) = match requested {
        Some((rx, ry)) if rx.is_finite() && ry.is_finite() => (rx, ry),
        _ => (cx + (cw - w) * 0.5, cy + (ch - h) * 0.5),
    };
    let max_x = (cx + cw - w).max(cx);
    let max_y = (cy + ch - h).max(cy);
    x = x.clamp(cx, max_x);
    y = y.clamp(cy, max_y);
    (x, y, w, h)
}

/// Captures the opener WebView2 assigned when this view was created as a popup.
/// Script cannot invent a new opener; it can only keep the engine-provided one.
pub fn popup_init_script(shield_css: &str) -> String {
    let css_lit = serde_json::to_string(shield_css).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"(function() {{
  try {{
    var captured = window.opener;
    if (captured) {{
      Object.defineProperty(window, 'opener', {{
        configurable: true,
        enumerable: true,
        get: function() {{ return captured; }},
        set: function() {{}}
      }});
    }}
  }} catch (e) {{}}
  var css = {css_lit};
  if (css) {{
    try {{
      var sheet = new CSSStyleSheet();
      sheet.replaceSync(css);
      document.adoptedStyleSheets = document.adoptedStyleSheets.concat([sheet]);
    }} catch (e) {{
      var style = document.createElement('style');
      style.textContent = css;
      (document.documentElement || document.head).appendChild(style);
    }}
  }}
  if (window.__siftPopupChrome) return;
  window.__siftPopupChrome = true;
  function post(msg) {{
    try {{ window.ipc.postMessage(JSON.stringify(msg)); }} catch (e) {{}}
  }}
  function installBar() {{
    if (!document.documentElement || document.getElementById('sift-popup-bar')) return;
    var bar = document.createElement('div');
    bar.id = 'sift-popup-bar';
    bar.setAttribute('style', 'position:fixed;top:0;left:0;right:0;height:32px;z-index:2147483647;display:flex;align-items:center;gap:8px;padding:0 8px 0 12px;background:#1c1c1f;color:#f3f3f3;font:12px/32px system-ui,sans-serif;cursor:move;user-select:none;box-sizing:border-box;');
    var title = document.createElement('span');
    title.id = 'sift-popup-title';
    title.style.cssText = 'flex:1;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;';
    title.textContent = document.title || location.hostname || 'Popup';
    var close = document.createElement('button');
    close.type = 'button';
    close.textContent = '×';
    close.title = 'Close';
    close.setAttribute('style', 'width:22px;height:22px;border:0;border-radius:6px;background:transparent;color:inherit;font-size:16px;cursor:pointer;');
    close.addEventListener('click', function(e) {{
      e.preventDefault();
      e.stopPropagation();
      post({{ type: 'siftPopupClose' }});
      try {{ window.close(); }} catch (err) {{}}
    }});
    bar.appendChild(title);
    bar.appendChild(close);
    document.documentElement.appendChild(bar);
    document.documentElement.style.paddingTop = '32px';
    var dragging = false;
    bar.addEventListener('pointerdown', function(e) {{
      if (e.button !== 0 || (e.target && e.target.closest && e.target.closest('button'))) return;
      dragging = true;
      try {{ bar.setPointerCapture(e.pointerId); }} catch (err) {{}}
      post({{ type: 'siftPopupDrag', phase: 'start', x: e.screenX, y: e.screenY }});
    }});
    bar.addEventListener('pointermove', function(e) {{
      if (!dragging) return;
      post({{ type: 'siftPopupDrag', phase: 'move', x: e.screenX, y: e.screenY }});
    }});
    function endDrag(e) {{
      if (!dragging) return;
      dragging = false;
      post({{ type: 'siftPopupDrag', phase: 'end', x: e.screenX, y: e.screenY }});
    }}
    bar.addEventListener('pointerup', endDrag);
    bar.addEventListener('pointercancel', endDrag);
  }}
  installBar();
  document.addEventListener('DOMContentLoaded', installBar);
  try {{
    var titleEl = document.querySelector('title');
    if (titleEl) new MutationObserver(function() {{
      var label = document.getElementById('sift-popup-title');
      if (label) label.textContent = document.title || location.hostname || 'Popup';
    }}).observe(titleEl, {{ childList: true }});
  }} catch (e) {{}}
}})();"#
    )
}

#[cfg(test)]
mod tests {
    use super::is_sign_in_popup as ok;
    use super::*;

    #[test]
    fn real_sign_in_pages_qualify() {
        assert!(ok("https://accounts.google.com/o/oauth2/v2/auth?client_id=1"));
        assert!(ok("https://github.com/login/oauth/authorize"));
        assert!(ok("https://corp.okta.com/oauth2/default/v1/authorize"));
        assert!(ok("https://LOGIN.microsoftonline.com:443/common"));
    }

    #[test]
    fn tricks_do_not_qualify() {
        assert!(!ok("https://ads.example/?x=/oauth"));
        assert!(!ok("https://ads.example/#accounts.google.com"));
        assert!(!ok("https://accounts.google.com.evil.example/"));
        assert!(!ok("https://accounts.google.com@evil.example/"));
        assert!(!ok("https://evil.example/myoauth2page"));
        assert!(!ok("http://accounts.google.com/"));
        assert!(!ok("https://github.com/loginfake"));
    }

    #[test]
    fn honors_requested_popup_size_with_fallback() {
        assert_eq!(
            clamp_popup_size(Some(520.0), Some(700.0), DEFAULT_SIGN_IN_WIDTH, DEFAULT_SIGN_IN_HEIGHT),
            (520.0, 700.0)
        );
        assert_eq!(
            clamp_popup_size(None, None, DEFAULT_SIGN_IN_WIDTH, DEFAULT_SIGN_IN_HEIGHT),
            (DEFAULT_SIGN_IN_WIDTH, DEFAULT_SIGN_IN_HEIGHT)
        );
        assert_eq!(
            clamp_popup_size(Some(40.0), Some(40.0), DEFAULT_SIGN_IN_WIDTH, DEFAULT_SIGN_IN_HEIGHT),
            (DEFAULT_SIGN_IN_WIDTH, DEFAULT_SIGN_IN_HEIGHT)
        );
    }

    #[test]
    fn keeps_popup_on_the_page_card() {
        let placed = place_popup((100.0, 50.0, 800.0, 600.0), (480.0, 640.0), None);
        assert_eq!(placed.2, 480.0);
        assert_eq!(placed.3, 600.0);
        assert!(placed.0 >= 100.0 && placed.1 >= 50.0);
        let pinned = place_popup((0.0, 0.0, 400.0, 400.0), (300.0, 300.0), Some((900.0, 900.0)));
        assert_eq!(pinned, (100.0, 100.0, 300.0, 300.0));
    }

    #[test]
    fn popup_script_installs_a_drag_bar() {
        let js = popup_init_script("");
        assert!(js.contains("sift-popup-bar"));
        assert!(js.contains("siftPopupDrag"));
        assert!(js.contains("siftPopupClose"));
    }
}
