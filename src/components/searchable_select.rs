use leptos::prelude::*;
use wasm_bindgen::JsCast;

/// A single option in the searchable select.
#[derive(Debug, Clone, PartialEq)]
pub struct SelectOption {
    pub value: String,
    pub label: String,
    pub group: String,
}

/// Options shown at once; typing narrows the rest. Bambu Studio installs
/// thousands of presets, and drawing them all froze the page on each key.
const SHOWN_LIMIT: usize = 60;

/// The options that match `query`, grouped, at most [`SHOWN_LIMIT`] of them,
/// and how many match in all.
fn grouped(options: &[SelectOption], query: &str) -> (Vec<(String, Vec<SelectOption>)>, usize) {
    let query = query.to_lowercase();
    let mut total = 0;
    let mut groups: Vec<(String, Vec<SelectOption>)> = Vec::new();
    for opt in options {
        if !query.is_empty() && !opt.label.to_lowercase().contains(&query) {
            continue;
        }
        total += 1;
        if total > SHOWN_LIMIT {
            continue;
        }
        match groups.iter_mut().find(|(name, _)| *name == opt.group) {
            Some((_, items)) => items.push(opt.clone()),
            None => groups.push((opt.group.clone(), vec![opt.clone()])),
        }
    }
    (groups, total)
}

/// A searchable dropdown select component.
///
/// Replaces a native `<select>` with a text input that filters options
/// and a dropdown list grouped by category.
#[component]
pub fn SearchableSelect(
    /// Unique ID for this select instance.
    id: &'static str,
    /// Placeholder text shown when nothing is selected.
    placeholder: &'static str,
    /// All available options.
    options: Signal<Vec<SelectOption>>,
    /// The currently selected value.
    value: ReadSignal<String>,
    /// Callback when a value is selected.
    on_select: impl Fn(String) + 'static + Copy + Send + Sync,
) -> impl IntoView {
    let (is_open, set_is_open) = signal(false);
    let (search_text, set_search_text) = signal(String::new());

    // Get display label for current selection
    let display_label = move || {
        let val = value.get();
        if val.is_empty() {
            return String::new();
        }
        options
            .with(|all| all.iter().find(|o| o.value == val).map(|o| o.label.clone()))
            .unwrap_or(val)
    };

    let grouped_options = move || options.with(|all| search_text.with(|query| grouped(all, query)));

    let on_input_focus = move |_: leptos::ev::FocusEvent| {
        set_is_open.set(true);
        set_search_text.set(String::new());
    };

    let on_input_change = move |ev: leptos::ev::Event| {
        set_search_text.set(event_target_value(&ev));
        set_is_open.set(true);
    };

    let on_select_option = move |val: String| {
        on_select(val);
        set_is_open.set(false);
        set_search_text.set(String::new());
    };

    let on_clear = move |ev: leptos::ev::MouseEvent| {
        ev.prevent_default();
        ev.stop_propagation();
        on_select(String::new());
        set_search_text.set(String::new());
    };

    // Close dropdown when clicking outside.
    //
    // Bug fix: previously this used `closure.forget()` for every open/close
    // toggle, leaking a fresh `mousedown` listener into `window` on each pass.
    // We now stash the current closure in a `StoredValue` (LocalStorage variant
    // since `Closure` is not Send) and clean up the previous listener before
    // installing a new one (and again on unmount).
    let container_ref = NodeRef::<leptos::html::Div>::new();

    use wasm_bindgen::closure::Closure as WbClosure;
    let listener: StoredValue<Option<WbClosure<dyn Fn(web_sys::MouseEvent)>>, LocalStorage> =
        StoredValue::new_local(None);

    let cleanup_listener = move || {
        listener.update_value(|slot| {
            if let Some(closure) = slot.take() {
                if let Some(win) = web_sys::window() {
                    let _ = win.remove_event_listener_with_callback(
                        "mousedown",
                        closure.as_ref().unchecked_ref(),
                    );
                }
                drop(closure);
            }
        });
    };

    Effect::new(move |_| {
        // Always tear down any stale listener from the previous run.
        cleanup_listener();

        if !is_open.get() {
            return;
        }

        let Some(container) = container_ref.get() else {
            return;
        };

        let closure =
            WbClosure::<dyn Fn(web_sys::MouseEvent)>::new(move |ev: web_sys::MouseEvent| {
                if let Some(target) = ev.target() {
                    if let Some(node) = target.dyn_ref::<web_sys::Node>() {
                        if !container.contains(Some(node)) {
                            set_is_open.set(false);
                        }
                    }
                }
            });

        if let Some(window) = web_sys::window() {
            let _ = window
                .add_event_listener_with_callback("mousedown", closure.as_ref().unchecked_ref());
        }

        listener.update_value(|slot| *slot = Some(closure));
    });

    on_cleanup(move || {
        cleanup_listener();
    });

    let dropdown_id = format!("{}-dropdown", id);

    view! {
        <div
            class="searchable-select"
            class:open=move || is_open.get()
            node_ref=container_ref
        >
            <style>{include_str!("searchable_select.css")}</style>

            {move || {
                if is_open.get() {
                    // Open state: show search input
                    view! {
                        <input
                            type="text"
                            class="ss-search input"
                            placeholder="Type to search..."
                            prop:value=move || search_text.get()
                            on:input=on_input_change
                            on:focus=on_input_focus
                            autofocus=true
                        />
                    }.into_any()
                } else {
                    // Closed state: show selected value or placeholder
                    let has_value = !value.get().is_empty();
                    let label = display_label();
                    let display_text = if label.is_empty() {
                        placeholder.to_string()
                    } else {
                        label
                    };

                    if has_value {
                        view! {
                            <div
                                class="ss-display has-value"
                                on:click=move |_| { set_is_open.set(true); set_search_text.set(String::new()); }
                            >
                                <span class="ss-display-text">{display_text}</span>
                                <button
                                    class="ss-clear"
                                    on:click=on_clear
                                    title="Clear selection"
                                >
                                    "\u{2715}"
                                </button>
                                <span class="ss-chevron">"\u{25BE}"</span>
                            </div>
                        }.into_any()
                    } else {
                        view! {
                            <div
                                class="ss-display"
                                on:click=move |_| { set_is_open.set(true); set_search_text.set(String::new()); }
                            >
                                <span class="ss-display-text">{display_text}</span>
                                <span class="ss-chevron">"\u{25BE}"</span>
                            </div>
                        }.into_any()
                    }
                }
            }}

            {move || {
                if !is_open.get() {
                    return view! { <div style="display:none"></div> }.into_any();
                }

                let (groups, count) = grouped_options();

                if count == 0 {
                    return view! {
                        <div class="ss-dropdown">
                            <div class="ss-empty">"No matching profiles"</div>
                        </div>
                    }.into_any();
                }

                let group_views: Vec<_> = groups.into_iter().map(|(group_name, items)| {
                    let item_views: Vec<_> = items.into_iter().map(|opt| {
                        let val = opt.value.clone();
                        let is_selected = value.get() == val;
                        let selected_class = if is_selected { "ss-option selected" } else { "ss-option" };
                        view! {
                            <div
                                class={selected_class}
                                on:mousedown=move |_| on_select_option(val.clone())
                            >
                                {opt.label}
                            </div>
                        }
                    }).collect();

                    view! {
                        <div class="ss-group">
                            <div class="ss-group-label">{group_name}</div>
                            {item_views}
                        </div>
                    }
                }).collect();

                let mut count_label =
                    format!("{} profile{}", count, if count == 1 { "" } else { "s" });
                if count > SHOWN_LIMIT {
                    count_label.push_str(". Type more to narrow the list.");
                }

                view! {
                    <div class="ss-dropdown" id={dropdown_id.clone()}>
                        <div class="ss-options">
                            {group_views}
                            <div class="ss-count">{count_label}</div>
                        </div>
                    </div>
                }.into_any()
            }}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_list_is_cut_and_still_counted() {
        let option = |i: usize, group: &str| SelectOption {
            value: format!("/{group}/{i}"),
            label: format!("{group} PLA {i}"),
            group: group.to_string(),
        };
        let mut all: Vec<_> = (0..5).map(|i| option(i, "Mine")).collect();
        all.extend((0..2000).map(|i| option(i, "Factory")));

        let (groups, total) = grouped(&all, "");
        assert_eq!(total, 2005);
        let sizes: Vec<_> = groups.iter().map(|(n, v)| (n.as_str(), v.len())).collect();
        assert_eq!(sizes, [("Mine", 5), ("Factory", SHOWN_LIMIT - 5)]);

        let (groups, total) = grouped(&all, "factory pla 1999");
        assert_eq!((groups.len(), total), (1, 1));
        assert_eq!(groups[0].1[0].value, "/Factory/1999");
    }
}
