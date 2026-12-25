// Copyright 2022 The AccessKit Authors. All rights reserved.
// Licensed under the Apache License, Version 2.0 (found in
// the LICENSE-APACHE file) or the MIT license (found in
// the LICENSE-MIT file), at your option.

// Derived from Chromium's accessibility abstraction.
// Copyright 2017 The Chromium Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE.chromium file.

use crate::{
    AdapterCallback, CacheEvent, Event, ObjectEvent, WindowEvent,
    context::{ActionHandlerNoMut, ActionHandlerWrapper, AppContext, Context},
    filters::filter,
    node::{NodeIdOrRoot, NodeWrapper, PlatformNode, PlatformRoot},
    util::WindowBounds,
};
use accesskit::{ActionHandler, Role, TreeUpdate};
use accesskit_consumer::{FilterResult, Node, NodeId, Tree, TreeChangeHandler, TreeState};
use atspi_common::{InterfaceSet, Politeness, State};
use std::fmt::{Debug, Formatter};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicUsize, Ordering},
    },
};

/// RDX patch (#737, #738): how a node enters or leaves the client's tree. A node comes back
/// into view (or goes out of it) when `node_updated` sees its filter change: an ancestor
/// hidden and shown again, or the node moved out from under one, as GPUI does when a sheet
/// over the window closes. Such a node is not news: it is said again only where its words
/// changed while it was out of view.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Passage {
    /// Added to the tree or removed from it.
    Tree,
    /// Back into view or out of it, the node itself kept.
    View,
}

struct AdapterChangeHandler<'a> {
    adapter: &'a Adapter,
    added_nodes: HashSet<NodeId>,
    removed_nodes: HashSet<NodeId>,
    checked_text_change: HashSet<NodeId>,
    selection_changed: HashSet<NodeId>,
}

impl<'a> AdapterChangeHandler<'a> {
    fn new(adapter: &'a Adapter) -> Self {
        Self {
            adapter,
            added_nodes: HashSet::new(),
            removed_nodes: HashSet::new(),
            checked_text_change: HashSet::new(),
            selection_changed: HashSet::new(),
        }
    }

    fn add_node(&mut self, node: &Node, passage: Passage) {
        let id = node.id();
        if self.added_nodes.contains(&id) {
            return;
        }
        self.added_nodes.insert(id);
        // RDX patch (#737, #738): the words a live node carried as it left view. A node that
        // the consumer adds is new, whatever this held for its id.
        let words_as_it_left = self.adapter.out_of_view.lock().unwrap().remove(&id);

        let role = node.role();
        let is_root = node.is_root();
        let wrapper = NodeWrapper(node);
        let interfaces = wrapper.interfaces();
        self.adapter.register_interfaces(node.id(), interfaces);
        self.adapter.emit_cache_added(node.id());
        // RDX spike patch (G-1): a node id can come back (GPUI derives ids from element ids,
        // so a row filtered out and back, or a toast shown again, has its old id and so its
        // old object path). Its removal announced it defunct, and AT-SPI clients keep that
        // state for the path (libatspi updates its cached state set from state-changed
        // events, and Orca drops every event from an object whose cached state holds
        // DEFUNCT), so the returning node is said to be alive again.
        if self.adapter.defunct.lock().unwrap().remove(&id) {
            self.adapter
                .emit_object_event(id, ObjectEvent::StateChanged(State::Defunct, false));
        }
        if is_root && role == Role::Window {
            let adapter_index = self
                .adapter
                .context
                .read_app_context()
                .adapter_index(self.adapter.id)
                .unwrap();
            self.adapter.window_created(adapter_index, node.id());
        }

        let live = wrapper.live();
        if live != Politeness::None {
            if let Some(name) = wrapper.name() {
                let is_news = passage == Passage::Tree || words_as_it_left.as_ref() != Some(&name);
                if is_news {
                    self.adapter
                        .emit_object_event(node.id(), ObjectEvent::Announcement(name, live));
                }
            }
        }
        if let Some(true) = node.is_selected() {
            self.enqueue_selection_changed_if_needed(node);
        }
    }

    fn add_subtree(&mut self, node: &Node, passage: Passage) {
        self.add_node(node, passage);
        for child in node.filtered_children(&filter) {
            self.add_subtree(&child, passage);
        }
    }

    fn remove_node(&mut self, node: &Node, passage: Passage) {
        let id = node.id();
        if self.removed_nodes.contains(&id) {
            return;
        }
        self.removed_nodes.insert(id);
        // RDX patch (#737, #738): a live node that leaves view keeps its words here, so its
        // return says it again only if they changed (`add_node`).
        if passage == Passage::View {
            let wrapper = NodeWrapper(node);
            let words = wrapper.name().filter(|_| wrapper.live() != Politeness::None);
            let mut out_of_view = self.adapter.out_of_view.lock().unwrap();
            match words {
                Some(words) => out_of_view.insert(id, words),
                None => out_of_view.remove(&id),
            };
        }

        let role = node.role();
        let is_root = node.is_root();
        let wrapper = NodeWrapper(node);
        if is_root && role == Role::Window {
            self.adapter.window_destroyed(node.id());
        }
        self.adapter
            .emit_object_event(node.id(), ObjectEvent::StateChanged(State::Defunct, true));
        // RDX spike patch (G-1): remembered so a return of this id undoes it (`add_node`).
        self.adapter.defunct.lock().unwrap().insert(id);
        self.adapter.emit_cache_removed(node.id());
        self.adapter
            .unregister_interfaces(node.id(), wrapper.interfaces());
        if let Some(true) = node.is_selected() {
            self.enqueue_selection_changed_if_needed(node);
        }
    }

    fn remove_subtree(&mut self, node: &Node, passage: Passage) {
        for child in node.filtered_children(&filter) {
            self.remove_subtree(&child, passage);
        }
        self.remove_node(node, passage);
    }

    fn emit_text_change_if_needed_parent(&mut self, old_node: &Node, new_node: &Node) {
        if !new_node.supports_text_ranges() || !old_node.supports_text_ranges() {
            return;
        }
        let id = new_node.id();
        if self.checked_text_change.contains(&id) {
            return;
        }
        self.checked_text_change.insert(id);
        let old_text = old_node.document_range().text();
        let new_text = new_node.document_range().text();

        let mut old_chars = old_text.chars();
        let mut new_chars = new_text.chars();
        let mut prefix_usv_count = 0;
        let mut prefix_byte_count = 0;
        loop {
            match (old_chars.next(), new_chars.next()) {
                (Some(old_char), Some(new_char)) if old_char == new_char => {
                    prefix_usv_count += 1;
                    prefix_byte_count += new_char.len_utf8();
                }
                (None, None) => return,
                _ => break,
            }
        }

        let suffix_byte_count = old_text[prefix_byte_count..]
            .chars()
            .rev()
            .zip(new_text[prefix_byte_count..].chars().rev())
            .take_while(|(old_char, new_char)| old_char == new_char)
            .fold(0, |count, (c, _)| count + c.len_utf8());

        let old_content = &old_text[prefix_byte_count..old_text.len() - suffix_byte_count];
        if let Ok(length) = old_content.chars().count().try_into() {
            if length > 0 {
                self.adapter.emit_object_event(
                    id,
                    ObjectEvent::TextRemoved {
                        start_index: prefix_usv_count,
                        length,
                        content: old_content.to_string(),
                    },
                );
            }
        }

        let new_content = &new_text[prefix_byte_count..new_text.len() - suffix_byte_count];
        if let Ok(length) = new_content.chars().count().try_into() {
            if length > 0 {
                self.adapter.emit_object_event(
                    id,
                    ObjectEvent::TextInserted {
                        start_index: prefix_usv_count,
                        length,
                        content: new_content.to_string(),
                    },
                );
            }
        }
    }

    fn emit_text_change_if_needed(&mut self, old_node: &Node, new_node: &Node) {
        if let Role::TextRun | Role::GenericContainer = new_node.role() {
            if let (Some(old_parent), Some(new_parent)) = (
                old_node.filtered_parent(&filter),
                new_node.filtered_parent(&filter),
            ) {
                self.emit_text_change_if_needed_parent(&old_parent, &new_parent);
            }
        } else {
            self.emit_text_change_if_needed_parent(old_node, new_node);
        }
    }

    fn emit_text_selection_change(&self, old_node: Option<&Node>, new_node: &Node) {
        if !new_node.supports_text_ranges() {
            return;
        }
        let Some(old_node) = old_node else {
            if let Some(selection) = new_node.text_selection() {
                if !selection.is_degenerate() {
                    self.adapter
                        .emit_object_event(new_node.id(), ObjectEvent::TextSelectionChanged);
                }
            }
            if let Some(selection_focus) = new_node.text_selection_focus() {
                if let Ok(offset) = selection_focus.to_global_usv_index().try_into() {
                    self.adapter
                        .emit_object_event(new_node.id(), ObjectEvent::CaretMoved(offset));
                }
            }
            return;
        };
        if !old_node.is_focused() || new_node.raw_text_selection() == old_node.raw_text_selection()
        {
            return;
        }

        if let Some(selection) = new_node.text_selection() {
            if !selection.is_degenerate()
                || old_node
                    .text_selection()
                    .map(|selection| !selection.is_degenerate())
                    .unwrap_or(false)
            {
                self.adapter
                    .emit_object_event(new_node.id(), ObjectEvent::TextSelectionChanged);
            }
        }

        let old_caret_position = old_node
            .raw_text_selection()
            .map(|selection| selection.focus);
        let new_caret_position = new_node
            .raw_text_selection()
            .map(|selection| selection.focus);
        if old_caret_position != new_caret_position {
            if let Some(selection_focus) = new_node.text_selection_focus() {
                if let Ok(offset) = selection_focus.to_global_usv_index().try_into() {
                    self.adapter
                        .emit_object_event(new_node.id(), ObjectEvent::CaretMoved(offset));
                }
            }
        }
    }

    fn enqueue_selection_changed_if_needed_parent(&mut self, node: Node) {
        if !node.is_container_with_selectable_children() {
            return;
        }
        let id = node.id();
        if self.selection_changed.contains(&id) {
            return;
        }
        self.selection_changed.insert(id);
    }

    fn enqueue_selection_changed_if_needed(&mut self, node: &Node) {
        if !node.is_item_like() {
            return;
        }
        if let Some(node) = node.selection_container(&filter) {
            self.enqueue_selection_changed_if_needed_parent(node);
        }
    }

    fn emit_selection_changed(&mut self) {
        for id in self.selection_changed.iter() {
            // RDX patch (#737): a container that entered the client's tree in this update (added,
            // or back in view as a sheet over it closes) is read with its selection from its
            // cache addition; a selection change on it made Orca say its selected tab again
            // after the words of where focus landed.
            if self.removed_nodes.contains(id) || self.added_nodes.contains(id) {
                continue;
            }
            self.adapter
                .emit_object_event(*id, ObjectEvent::SelectionChanged);
        }
    }
}

impl TreeChangeHandler for AdapterChangeHandler<'_> {
    fn node_added(&mut self, node: &Node) {
        if filter(node) == FilterResult::Include {
            self.add_node(node, Passage::Tree);
        }
    }

    fn node_updated(&mut self, old_node: &Node, new_node: &Node) {
        self.emit_text_change_if_needed(old_node, new_node);
        let filter_old = filter(old_node);
        let filter_new = filter(new_node);
        if filter_new != filter_old {
            if filter_new == FilterResult::Include {
                if filter_old == FilterResult::ExcludeSubtree {
                    self.add_subtree(new_node, Passage::View);
                } else {
                    self.add_node(new_node, Passage::View);
                }
            } else if filter_old == FilterResult::Include {
                if filter_new == FilterResult::ExcludeSubtree {
                    self.remove_subtree(old_node, Passage::View);
                } else {
                    self.remove_node(old_node, Passage::View);
                }
            }
        } else if filter_new == FilterResult::Include {
            let old_wrapper = NodeWrapper(old_node);
            let new_wrapper = NodeWrapper(new_node);
            let old_interfaces = old_wrapper.interfaces();
            let new_interfaces = new_wrapper.interfaces();
            let kept_interfaces = old_interfaces & new_interfaces;
            self.adapter
                .unregister_interfaces(new_wrapper.id(), old_interfaces ^ kept_interfaces);
            self.adapter
                .register_interfaces(new_node.id(), new_interfaces ^ kept_interfaces);
            // RDX patch (#703): libatspi keeps a node's interface set from its AddAccessible
            // and nothing else updates it, so a node that gained or lost an interface (a
            // button enabled, which gains Action) is announced again; libatspi applies that
            // in place. After the register call: events share one ordered queue, and a
            // client must find the new interface when it reacts.
            if new_interfaces != old_interfaces {
                self.adapter.emit_cache_added(new_node.id());
            }
            let bounds = *self.adapter.context.read_root_window_bounds();
            new_wrapper.notify_changes(&bounds, self.adapter, &old_wrapper);
            self.emit_text_selection_change(Some(old_node), new_node);
            if new_node.is_selected() != old_node.is_selected() {
                self.enqueue_selection_changed_if_needed(new_node);
            }
        }
    }

    fn focus_moved(&mut self, old_node: Option<&Node>, new_node: Option<&Node>) {
        if let (None, Some(new_node)) = (old_node, new_node) {
            if let Some(root_window) = root_window(new_node.tree_state) {
                self.adapter.window_activated(&NodeWrapper(&root_window));
            }
        } else if let (Some(old_node), None) = (old_node, new_node) {
            if let Some(root_window) = root_window(old_node.tree_state) {
                self.adapter.window_deactivated(&NodeWrapper(&root_window));
            }
        }
        if let Some(node) = new_node {
            self.adapter
                .emit_object_event(node.id(), ObjectEvent::StateChanged(State::Focused, true));
            self.emit_text_selection_change(None, node);
        }
        if let Some(node) = old_node {
            self.adapter
                .emit_object_event(node.id(), ObjectEvent::StateChanged(State::Focused, false));
        }
    }

    fn node_removed(&mut self, node: &Node) {
        // RDX patch (#737, #738): a node removed from the tree, in view or not, is new if its
        // id is added again.
        self.adapter.out_of_view.lock().unwrap().remove(&node.id());
        if filter(node) == FilterResult::Include {
            self.remove_node(node, Passage::Tree);
        }
    }
}

static NEXT_ADAPTER_ID: AtomicUsize = AtomicUsize::new(0);

/// If you use this function, you must ensure that only one adapter at a time
/// has a given ID.
pub fn next_adapter_id() -> usize {
    NEXT_ADAPTER_ID.fetch_add(1, Ordering::Relaxed)
}

pub struct Adapter {
    id: usize,
    callback: Box<dyn AdapterCallback + Send + Sync>,
    context: Arc<Context>,
    /// RDX spike patch (G-1): the node ids this adapter announced defunct and that have not
    /// come back since (`AdapterChangeHandler::add_node`).
    defunct: Mutex<HashSet<NodeId>>,
    /// RDX patch (#737, #738): the words of each live node that went out of view and has not
    /// come back or been removed since (`AdapterChangeHandler::remove_node`, `add_node`).
    out_of_view: Mutex<HashMap<NodeId, String>>,
}

impl Debug for Adapter {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Adapter")
            .field("id", &self.id)
            .field("callback", &"AdapterCallback")
            .field("context", &self.context)
            .finish()
    }
}

impl Adapter {
    pub fn new(
        app_context: &Arc<RwLock<AppContext>>,
        callback: impl 'static + AdapterCallback + Send + Sync,
        initial_state: TreeUpdate,
        is_window_focused: bool,
        root_window_bounds: WindowBounds,
        action_handler: impl 'static + ActionHandler + Send,
    ) -> Self {
        let id = next_adapter_id();
        Self::with_id(
            id,
            app_context,
            callback,
            initial_state,
            is_window_focused,
            root_window_bounds,
            action_handler,
        )
    }

    pub fn with_id(
        id: usize,
        app_context: &Arc<RwLock<AppContext>>,
        callback: impl 'static + AdapterCallback + Send + Sync,
        initial_state: TreeUpdate,
        is_window_focused: bool,
        root_window_bounds: WindowBounds,
        action_handler: impl 'static + ActionHandler + Send,
    ) -> Self {
        Self::with_wrapped_action_handler(
            id,
            app_context,
            callback,
            initial_state,
            is_window_focused,
            root_window_bounds,
            Arc::new(ActionHandlerWrapper::new(action_handler)),
        )
    }

    /// This is an implementation detail of `accesskit_unix`, required for
    /// robust state transitions with minimal overhead.
    pub fn with_wrapped_action_handler(
        id: usize,
        app_context: &Arc<RwLock<AppContext>>,
        callback: impl 'static + AdapterCallback + Send + Sync,
        initial_state: TreeUpdate,
        is_window_focused: bool,
        root_window_bounds: WindowBounds,
        action_handler: Arc<dyn ActionHandlerNoMut + Send + Sync>,
    ) -> Self {
        let tree = Tree::new(initial_state, is_window_focused);
        let focus_id = tree.state().focus().map(|node| node.id());
        let context = Context::new(app_context, tree, action_handler, root_window_bounds);
        context.write_app_context().push_adapter(id, &context);
        let adapter = Self {
            id,
            callback: Box::new(callback),
            context,
            defunct: Mutex::new(HashSet::new()),
            out_of_view: Mutex::new(HashMap::new()),
        };
        adapter.register_tree();
        if let Some(id) = focus_id {
            adapter.emit_object_event(id, ObjectEvent::StateChanged(State::Focused, true));
        }
        adapter
    }

    fn register_tree(&self) {
        fn add_children(node: Node<'_>, to_add: &mut Vec<(NodeId, InterfaceSet)>) {
            for child in node.filtered_children(&filter) {
                let child_id = child.id();
                let wrapper = NodeWrapper(&child);
                let interfaces = wrapper.interfaces();
                to_add.push((child_id, interfaces));
                add_children(child, to_add);
            }
        }

        let mut objects_to_add = Vec::new();

        let (adapter_index, root_id) = {
            let tree = self.context.read_tree();
            let tree_state = tree.state();
            let mut app_context = self.context.write_app_context();
            app_context.toolkit_name = Some(tree_state.toolkit_name().to_string());
            app_context.toolkit_version = tree_state.toolkit_version().map(|s| s.to_string());
            let adapter_index = app_context.adapter_index(self.id).unwrap();
            let root = tree_state.root();
            let root_id = root.id();
            let wrapper = NodeWrapper(&root);
            objects_to_add.push((root_id, wrapper.interfaces()));
            add_children(root, &mut objects_to_add);
            (adapter_index, root_id)
        };

        for (id, interfaces) in objects_to_add {
            self.register_interfaces(id, interfaces);
            if id == root_id {
                self.window_created(adapter_index, id);
            }
        }
    }

    pub fn platform_node(&self, id: NodeId) -> PlatformNode {
        PlatformNode::new(&self.context, self.id, id)
    }

    pub fn root_id(&self) -> NodeId {
        self.context.read_tree().state().root_id()
    }

    pub fn platform_root(&self) -> PlatformRoot {
        PlatformRoot::new(&self.context.app_context)
    }

    fn register_interfaces(&self, id: NodeId, new_interfaces: InterfaceSet) {
        self.callback.register_interfaces(self, id, new_interfaces);
    }

    fn unregister_interfaces(&self, id: NodeId, old_interfaces: InterfaceSet) {
        self.callback
            .unregister_interfaces(self, id, old_interfaces);
    }

    pub(crate) fn emit_object_event(&self, target: NodeId, event: ObjectEvent) {
        let target = NodeIdOrRoot::Node(target);
        self.callback
            .emit_event(self, Event::Object { target, event });
    }

    fn emit_root_object_event(&self, event: ObjectEvent) {
        let target = NodeIdOrRoot::Root;
        self.callback
            .emit_event(self, Event::Object { target, event });
    }

    fn emit_cache_added(&self, target: NodeId) {
        self.callback
            .emit_event(self, Event::Cache(CacheEvent::Added(target)));
    }

    fn emit_cache_removed(&self, target: NodeId) {
        self.callback
            .emit_event(self, Event::Cache(CacheEvent::Removed(target)));
    }

    pub fn set_root_window_bounds(&mut self, new_bounds: WindowBounds) {
        let mut bounds = self.context.root_window_bounds.write().unwrap();
        *bounds = new_bounds;
    }

    pub fn update(&mut self, update: TreeUpdate) {
        let mut handler = AdapterChangeHandler::new(self);
        let mut tree = self.context.tree.write().unwrap();
        tree.update_and_process_changes(update, &mut handler);
        drop(tree);
        handler.emit_selection_changed();
    }

    pub fn update_window_focus_state(&mut self, is_focused: bool) {
        let mut handler = AdapterChangeHandler::new(self);
        let mut tree = self.context.tree.write().unwrap();
        tree.update_host_focus_state_and_process_changes(is_focused, &mut handler);
    }

    fn window_created(&self, adapter_index: usize, window: NodeId) {
        self.emit_root_object_event(ObjectEvent::ChildAdded(adapter_index, window));
    }

    fn window_activated(&self, window: &NodeWrapper<'_>) {
        self.callback.emit_event(
            self,
            Event::Window {
                target: window.id(),
                name: window.name().unwrap_or_default(),
                event: WindowEvent::Activated,
            },
        );
        self.emit_object_event(window.id(), ObjectEvent::StateChanged(State::Active, true));
        self.emit_root_object_event(ObjectEvent::ActiveDescendantChanged(window.id()));
    }

    fn window_deactivated(&self, window: &NodeWrapper<'_>) {
        self.callback.emit_event(
            self,
            Event::Window {
                target: window.id(),
                name: window.name().unwrap_or_default(),
                event: WindowEvent::Deactivated,
            },
        );
        self.emit_object_event(window.id(), ObjectEvent::StateChanged(State::Active, false));
    }

    fn window_destroyed(&self, window: NodeId) {
        self.emit_root_object_event(ObjectEvent::ChildRemoved(window));
    }

    pub fn id(&self) -> usize {
        self.id
    }

    pub fn is_window_focused(&self) -> bool {
        self.context.read_tree().state().is_host_focused()
    }

    pub fn root_window_bounds(&self) -> WindowBounds {
        *self.context.read_root_window_bounds()
    }

    /// This is an implementation detail of `accesskit_unix`, required for
    /// robust state transitions with minimal overhead.
    pub fn wrapped_action_handler(&self) -> Arc<dyn ActionHandlerNoMut + Send + Sync> {
        Arc::clone(&self.context.action_handler)
    }
}

fn root_window(current_state: &TreeState) -> Option<Node<'_>> {
    const WINDOW_ROLES: &[Role] = &[Role::AlertDialog, Role::Dialog, Role::Window];
    let root = current_state.root();
    if WINDOW_ROLES.contains(&root.role()) {
        Some(root)
    } else {
        None
    }
}

impl Drop for Adapter {
    fn drop(&mut self) {
        let root_id = self.context.read_tree().state().root_id();
        self.window_destroyed(root_id);
        // Note: We deliberately do the following here, not in a Drop
        // implementation on context, because AppContext owns a second
        // strong reference to Context, and we need that to be released.
        self.context.write_app_context().remove_adapter(self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::Adapter;
    use crate::{
        AdapterCallback, AppContext, CacheEvent, Event, InterfaceSet, NodeIdOrRoot, ObjectEvent,
        WindowBounds,
    };
    use accesskit::{
        Action, ActionHandler, ActionRequest, Live, Node, NodeId as LocalNodeId, Role, Tree, TreeId,
        TreeUpdate,
    };
    use accesskit_consumer::NodeId;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum CacheOp {
        Added(NodeId),
        Removed(NodeId),
    }

    /// What a screen reader is told of an update: a live region's words, or that a
    /// container's selection changed. Nodes go by their local ids.
    #[derive(Clone, Debug, PartialEq)]
    enum Said {
        Announced(u64, String),
        SelectionChanged(u64),
    }

    /// What a callback recorded, shared with the test that reads it.
    type Log<T> = Arc<Mutex<Vec<T>>>;

    struct CapturingCallback {
        ops: Log<CacheOp>,
        said: Log<Said>,
    }

    /// The local id of a node of the root tree (`From<NodeId> for u128` puts it in the high
    /// half).
    fn local(id: NodeId) -> u64 {
        (u128::from(id) >> 64) as u64
    }

    impl AdapterCallback for CapturingCallback {
        fn register_interfaces(&self, _: &Adapter, _: NodeId, _: InterfaceSet) {}
        fn unregister_interfaces(&self, _: &Adapter, _: NodeId, _: InterfaceSet) {}
        fn emit_event(&self, _: &Adapter, event: Event) {
            let mut ops = self.ops.lock().unwrap();
            let mut said = self.said.lock().unwrap();
            match event {
                Event::Cache(CacheEvent::Added(id)) => ops.push(CacheOp::Added(id)),
                Event::Cache(CacheEvent::Removed(id)) => ops.push(CacheOp::Removed(id)),
                Event::Object {
                    target: NodeIdOrRoot::Node(id),
                    event: ObjectEvent::Announcement(words, _),
                } => said.push(Said::Announced(local(id), words)),
                Event::Object {
                    target: NodeIdOrRoot::Node(id),
                    event: ObjectEvent::SelectionChanged,
                } => said.push(Said::SelectionChanged(local(id))),
                _ => {}
            }
        }
    }

    struct NoOpActionHandler;
    impl ActionHandler for NoOpActionHandler {
        fn do_action(&mut self, _request: ActionRequest) {}
    }

    fn with_children(role: Role, children: &[LocalNodeId]) -> Node {
        let mut node = Node::new(role);
        node.set_children(children.to_vec());
        node
    }

    fn build(initial: TreeUpdate) -> (Adapter, Log<CacheOp>) {
        let (adapter, ops, _) = build_hearing(initial);
        (adapter, ops)
    }

    fn build_hearing(initial: TreeUpdate) -> (Adapter, Log<CacheOp>, Log<Said>) {
        let ops = Arc::new(Mutex::new(Vec::new()));
        let said = Arc::new(Mutex::new(Vec::new()));
        let app_context = AppContext::new(None);
        let adapter = Adapter::new(
            &app_context,
            CapturingCallback {
                ops: ops.clone(),
                said: said.clone(),
            },
            initial,
            false,
            WindowBounds::default(),
            NoOpActionHandler,
        );
        (adapter, ops, said)
    }

    /// What the screen reader was told since this was last asked.
    fn heard(said: &Log<Said>) -> Vec<Said> {
        std::mem::take(&mut *said.lock().unwrap())
    }

    // The trees of the tests below: a window (0) whose content (1) a sheet hides and shows
    // again, a polite live region (2) such as a hosting card's progress words, and a tab list
    // (3) with its tabs (4, 5).
    const WINDOW: LocalNodeId = LocalNodeId(0);
    const CONTENT: LocalNodeId = LocalNodeId(1);
    const REGION: LocalNodeId = LocalNodeId(2);
    const TABS: LocalNodeId = LocalNodeId(3);
    const FIRST_TAB: LocalNodeId = LocalNodeId(4);
    const SECOND_TAB: LocalNodeId = LocalNodeId(5);

    fn whole_tree(nodes: Vec<(LocalNodeId, Node)>) -> TreeUpdate {
        TreeUpdate {
            nodes,
            tree: Some(Tree::new(WINDOW)),
            tree_id: TreeId::ROOT,
            focus: WINDOW,
        }
    }

    fn window(children: &[LocalNodeId]) -> (LocalNodeId, Node) {
        (WINDOW, with_children(Role::Window, children))
    }

    fn content(is_hidden: bool, children: &[LocalNodeId]) -> (LocalNodeId, Node) {
        let mut node = with_children(Role::Group, children);
        if is_hidden {
            node.set_hidden();
        }
        (CONTENT, node)
    }

    fn region(words: &str) -> (LocalNodeId, Node) {
        let mut node = Node::new(Role::Status);
        node.set_label(words);
        node.set_live(Live::Polite);
        (REGION, node)
    }

    fn tab(id: LocalNodeId, words: &str, is_selected: bool) -> (LocalNodeId, Node) {
        let mut node = Node::new(Role::Tab);
        node.set_label(words);
        node.set_selected(is_selected);
        (id, node)
    }

    fn tab_list(selected: LocalNodeId) -> Vec<(LocalNodeId, Node)> {
        vec![
            (TABS, with_children(Role::TabList, &[FIRST_TAB, SECOND_TAB])),
            tab(FIRST_TAB, "Computers", selected == FIRST_TAB),
            tab(SECOND_TAB, "This Computer", selected == SECOND_TAB),
        ]
    }

    fn initial_tree() -> TreeUpdate {
        TreeUpdate {
            nodes: vec![
                (
                    LocalNodeId(0),
                    with_children(Role::Window, &[LocalNodeId(1)]),
                ),
                (LocalNodeId(1), Node::new(Role::Button)),
            ],
            tree: Some(Tree::new(LocalNodeId(0))),
            tree_id: TreeId::ROOT,
            focus: LocalNodeId(0),
        }
    }

    fn update(nodes: Vec<(LocalNodeId, Node)>) -> TreeUpdate {
        TreeUpdate {
            nodes,
            tree: None,
            tree_id: TreeId::ROOT,
            focus: LocalNodeId(0),
        }
    }

    #[test]
    fn no_cache_events_on_construction() {
        let (_adapter, ops) = build(initial_tree());
        assert!(ops.lock().unwrap().is_empty());
    }

    #[test]
    fn add_node_emits_one_added() {
        let (mut adapter, ops) = build(initial_tree());
        ops.lock().unwrap().clear();
        adapter.update(update(vec![
            (
                LocalNodeId(0),
                with_children(Role::Window, &[LocalNodeId(1), LocalNodeId(2)]),
            ),
            (LocalNodeId(2), Node::new(Role::Button)),
        ]));
        let ops = ops.lock().unwrap();
        assert_eq!(ops.len(), 1);
        assert!(matches!(ops[0], CacheOp::Added(_)));
    }

    #[test]
    fn remove_node_emits_removed_for_same_id() {
        let (mut adapter, ops) = build(initial_tree());
        adapter.update(update(vec![
            (
                LocalNodeId(0),
                with_children(Role::Window, &[LocalNodeId(1), LocalNodeId(2)]),
            ),
            (LocalNodeId(2), Node::new(Role::Button)),
        ]));
        let added_id = match ops.lock().unwrap().as_slice() {
            [CacheOp::Added(id)] => *id,
            other => panic!("expected exactly one Added, got {other:?}"),
        };
        ops.lock().unwrap().clear();
        adapter.update(update(vec![(
            LocalNodeId(0),
            with_children(Role::Window, &[LocalNodeId(1)]),
        )]));
        assert_eq!(*ops.lock().unwrap(), vec![CacheOp::Removed(added_id)]);
    }

    #[test]
    fn subtree_add_emits_added_per_node() {
        let (mut adapter, ops) = build(initial_tree());
        ops.lock().unwrap().clear();
        adapter.update(update(vec![
            (
                LocalNodeId(0),
                with_children(Role::Window, &[LocalNodeId(1), LocalNodeId(2)]),
            ),
            (
                LocalNodeId(2),
                with_children(Role::Group, &[LocalNodeId(3), LocalNodeId(4)]),
            ),
            (LocalNodeId(3), Node::new(Role::Button)),
            (LocalNodeId(4), Node::new(Role::Button)),
        ]));
        let ops = ops.lock().unwrap();
        assert_eq!(ops.len(), 3);
        assert!(ops.iter().all(|op| matches!(op, CacheOp::Added(_))));
    }

    #[test]
    fn subtree_remove_emits_removed_per_node() {
        let (mut adapter, ops) = build(initial_tree());
        adapter.update(update(vec![
            (
                LocalNodeId(0),
                with_children(Role::Window, &[LocalNodeId(1), LocalNodeId(2)]),
            ),
            (
                LocalNodeId(2),
                with_children(Role::Group, &[LocalNodeId(3), LocalNodeId(4)]),
            ),
            (LocalNodeId(3), Node::new(Role::Button)),
            (LocalNodeId(4), Node::new(Role::Button)),
        ]));
        ops.lock().unwrap().clear();
        adapter.update(update(vec![(
            LocalNodeId(0),
            with_children(Role::Window, &[LocalNodeId(1)]),
        )]));
        let ops = ops.lock().unwrap();
        assert_eq!(ops.len(), 3);
        assert!(ops.iter().all(|op| matches!(op, CacheOp::Removed(_))));
    }

    #[test]
    fn filter_transition_into_tree_emits_added() {
        let mut hidden = Node::new(Role::Button);
        hidden.set_hidden();
        let (mut adapter, ops) = build(TreeUpdate {
            nodes: vec![
                (
                    LocalNodeId(0),
                    with_children(Role::Window, &[LocalNodeId(1), LocalNodeId(2)]),
                ),
                (LocalNodeId(1), Node::new(Role::Button)),
                (LocalNodeId(2), hidden),
            ],
            tree: Some(Tree::new(LocalNodeId(0))),
            tree_id: TreeId::ROOT,
            focus: LocalNodeId(0),
        });
        ops.lock().unwrap().clear();
        adapter.update(update(vec![(LocalNodeId(2), Node::new(Role::Button))]));
        let ops = ops.lock().unwrap();
        assert_eq!(ops.len(), 1);
        assert!(matches!(ops[0], CacheOp::Added(_)));
    }

    #[test]
    fn a_changed_interface_set_is_announced_again_and_other_updates_are_not() {
        let (mut adapter, ops) = build(initial_tree());
        adapter.update(update(vec![
            (
                LocalNodeId(0),
                with_children(Role::Window, &[LocalNodeId(1), LocalNodeId(2)]),
            ),
            (LocalNodeId(2), Node::new(Role::Button)),
        ]));
        let button = match ops.lock().unwrap().as_slice() {
            [CacheOp::Added(id)] => *id,
            other => panic!("expected exactly one Added, got {other:?}"),
        };

        // Clicking is what gives a button the Action interface.
        ops.lock().unwrap().clear();
        let mut clickable = Node::new(Role::Button);
        clickable.add_action(Action::Click);
        adapter.update(update(vec![(LocalNodeId(2), clickable.clone())]));
        let announced = ops.lock().unwrap().clone();
        assert_eq!(announced, vec![CacheOp::Added(button)]);

        ops.lock().unwrap().clear();
        clickable.set_label("Reset Now");
        adapter.update(update(vec![(LocalNodeId(2), clickable)]));
        let announced = ops.lock().unwrap().clone();
        assert_eq!(announced, vec![]);
    }

    #[test]
    fn filter_transition_out_of_tree_emits_removed() {
        let (mut adapter, ops) = build(initial_tree());
        ops.lock().unwrap().clear();
        let mut hidden = Node::new(Role::Button);
        hidden.set_hidden();
        adapter.update(update(vec![(LocalNodeId(1), hidden)]));
        let ops = ops.lock().unwrap();
        assert_eq!(ops.len(), 1);
        assert!(matches!(ops[0], CacheOp::Removed(_)));
    }

    #[test]
    fn a_live_region_back_in_view_with_the_words_it_left_with_is_not_announced_again() {
        // Its content hidden and shown again.
        let (mut adapter, _, said) = build_hearing(whole_tree(vec![
            window(&[CONTENT]),
            content(false, &[REGION]),
            region("Hosting started"),
        ]));
        adapter.update(update(vec![content(true, &[REGION])]));
        assert_eq!(heard(&said), vec![]);
        adapter.update(update(vec![content(false, &[REGION])]));
        assert_eq!(heard(&said), vec![]);

        // Moved under hidden content and back out of it, as GPUI draws a sheet over a page.
        let (mut adapter, _, said) =
            build_hearing(whole_tree(vec![window(&[REGION]), region("Hosting started")]));
        adapter.update(update(vec![window(&[CONTENT]), content(true, &[REGION])]));
        assert_eq!(heard(&said), vec![]);
        adapter.update(update(vec![window(&[REGION])]));
        assert_eq!(heard(&said), vec![]);
    }

    #[test]
    fn a_live_region_whose_words_changed_out_of_view_is_announced_as_it_returns() {
        let (mut adapter, _, said) = build_hearing(whole_tree(vec![
            window(&[CONTENT]),
            content(false, &[REGION]),
            region("Hosting started"),
        ]));
        adapter.update(update(vec![content(true, &[REGION])]));
        adapter.update(update(vec![region("Hosting stopped")]));
        assert_eq!(heard(&said), vec![]);
        adapter.update(update(vec![content(false, &[REGION])]));
        assert_eq!(
            heard(&said),
            vec![Said::Announced(2, "Hosting stopped".to_owned())]
        );
    }

    #[test]
    fn a_live_region_removed_and_added_again_out_of_view_is_announced_as_it_returns() {
        let (mut adapter, _, said) = build_hearing(whole_tree(vec![
            window(&[CONTENT]),
            content(false, &[REGION]),
            region("Hosting started"),
        ]));
        adapter.update(update(vec![content(true, &[REGION])]));
        adapter.update(update(vec![content(true, &[])]));
        adapter.update(update(vec![
            content(true, &[REGION]),
            region("Hosting started"),
        ]));
        assert_eq!(heard(&said), vec![]);
        adapter.update(update(vec![content(false, &[REGION])]));
        assert_eq!(
            heard(&said),
            vec![Said::Announced(2, "Hosting started".to_owned())]
        );
    }

    #[test]
    fn a_live_region_created_out_of_view_is_announced_as_its_content_returns() {
        let (mut adapter, _, said) =
            build_hearing(whole_tree(vec![window(&[CONTENT]), content(true, &[])]));
        adapter.update(update(vec![
            content(true, &[REGION]),
            region("Hosting started"),
        ]));
        assert_eq!(heard(&said), vec![]);
        adapter.update(update(vec![content(false, &[REGION])]));
        assert_eq!(
            heard(&said),
            vec![Said::Announced(2, "Hosting started".to_owned())]
        );
    }

    #[test]
    fn a_tab_list_that_enters_the_tree_says_no_selection_change() {
        // Back in view as the content that holds it returns.
        let mut nodes = vec![window(&[CONTENT]), content(false, &[TABS])];
        nodes.extend(tab_list(FIRST_TAB));
        let (mut adapter, _, said) = build_hearing(whole_tree(nodes));
        adapter.update(update(vec![content(true, &[TABS])]));
        heard(&said);
        adapter.update(update(vec![content(false, &[TABS])]));
        assert_eq!(heard(&said), vec![]);

        // Added outright.
        let (mut adapter, _, said) = build_hearing(whole_tree(vec![window(&[])]));
        let mut nodes = vec![window(&[TABS])];
        nodes.extend(tab_list(FIRST_TAB));
        adapter.update(update(nodes));
        assert_eq!(heard(&said), vec![]);
    }

    #[test]
    fn a_selected_tab_added_to_a_tab_list_already_there_says_its_selection_changed() {
        let (mut adapter, _, said) = build_hearing(whole_tree(vec![
            window(&[TABS]),
            (TABS, with_children(Role::TabList, &[FIRST_TAB])),
            tab(FIRST_TAB, "Computers", true),
        ]));
        adapter.update(update(tab_list(SECOND_TAB)));
        assert_eq!(heard(&said), vec![Said::SelectionChanged(3)]);
    }
}
