//! The chat beside a plan: the conversation between the person and the agent, as server-rendered
//! HTML.
//!
//! Chat text is untrusted. It is split into pieces and every piece goes through `esc`; none of it
//! is ever put inside a Datastar expression, where a `$` or an `@` would be read as code. An
//! expression that needs a text reads it from a data attribute.
//!
//! `#chat-live` is what a live update morphs. The form is outside it, so a redraw never replaces
//! what the person is typing.

use cel_app::{AgentPresence, Resolved, Target};
use cel_core::{
    Author, Id, MAX_MESSAGE_CHARS, Mention, Piece, Plan, PlanMessage, PlanNode, PlanNodeId, PlanNodeKind, pieces,
};
use serde_json::{Value, json};

use crate::base::Base;
use crate::page::LAYER_PARAM;
use crate::plan_page::{
    RELEASES_ROUTE, SELECTED_SIGNAL, clip, decide_href, is_open_decision, percent_encode, plan_href, status_label,
};
use crate::render::esc;

/// Leads to a diagram element wherever it is when the link is followed.
pub(crate) const OPEN_ROUTE: &str = "/open/";
/// The query parameter of a plan page that names the step to show.
pub(crate) const STEP_PARAM: &str = "step";
const QUOTE_CLIP_CHARS: usize = 120;

pub(crate) const STYLE: &str = r#"
  :root { --mine: #ddf4ff; --theirs: #f6f8fa; --ask: #fff8c5; --ask-line: #d4a72c; --ask-fg: #7d4e00; }
  @media (prefers-color-scheme: dark) { :root { --mine: #17406d; --theirs: #21262d; --ask: #2b2111; --ask-line: #6b5016; --ask-fg: #e3b341; } }
  #plan-columns { display: flex; gap: 16px; align-items: flex-start; }
  #plan-root { flex: 1 1 auto; min-width: 0; }
  #plan-tabs { display: flex; justify-content: flex-end; gap: 8px; margin: 0 0 8px; }
  #plan-tabs button, #plan-chat button, .write-about { font: inherit; color: inherit; background: var(--bg); border: 1px solid var(--line); border-radius: 6px; padding: 4px 10px; cursor: pointer; }
  #plan-tabs .tab { display: none; }
  .count { color: var(--ask-fg); font-weight: 600; margin-left: 6px; }
  .step-actions { margin-top: 16px; padding-top: 12px; border-top: 1px solid var(--line); }
  .write-about:hover, .write-about:focus-visible { border-color: var(--accent); color: var(--accent); }
  #plan-chat { position: sticky; top: 16px; flex: none; width: min(400px, 40vw); height: calc(100dvh - 32px); display: flex; flex-direction: column; box-sizing: border-box; border: 1px solid var(--line); border-radius: 8px; overflow: hidden; }
  #chat-live { flex: 1 1 auto; min-height: 0; display: flex; flex-direction: column; }
  #chat-head { padding: 10px 12px; border-bottom: 1px solid var(--line); }
  #chat-head h2 { font-size: 15px; margin: 0; }
  #chat-waiting { margin: 0; padding: 8px 12px; background: var(--ask); color: var(--ask-fg); border-bottom: 1px solid var(--ask-line); }
  #chat-waiting a { color: inherit; }
  #chat-log { flex: 1 1 auto; min-height: 0; overflow-y: auto; padding: 12px; display: flex; flex-direction: column; gap: 10px; }
  .msg { max-width: 88%; box-sizing: border-box; padding: 8px 12px; border-radius: 12px; overflow-wrap: anywhere; scroll-margin: 12px; }
  .msg.agent { align-self: flex-start; background: var(--theirs); }
  .msg.user { align-self: flex-end; background: var(--mine); }
  .msg.asks { max-width: 100%; width: 100%; border: 1px solid var(--line); }
  .msg.asks.open { background: var(--ask); border-color: var(--ask-line); }
  .msg.asks.open .who { color: var(--ask-fg); font-weight: 600; }
  .msg:target { outline: 2px solid var(--accent); outline-offset: 1px; }
  .msg .text { white-space: pre-wrap; }
  .msg .who, .msg .meta { font-size: 11px; color: var(--muted); }
  .msg .meta { display: flex; flex-wrap: wrap; gap: 4px 8px; align-items: center; margin-top: 4px; }
  #plan-chat .msg .reply { border: 0; background: none; padding: 4px; color: var(--accent); font-size: 11px; }
  .msg .quote { display: block; margin: 0 0 4px; padding-left: 8px; border-left: 2px solid var(--muted); color: var(--muted); font-size: 12px; text-decoration: none; }
  .msg .gone { color: var(--muted); text-decoration: line-through; }
  .msg .outcome { margin: 6px 0 0; font-weight: 600; }
  #plan-chat .msg .opt { display: block; width: 100%; min-height: 44px; margin-top: 8px; padding: 8px 12px; text-align: left; border-color: var(--ask-line); }
  #plan-chat .msg .opt:hover, #plan-chat .msg .opt:focus-visible { border-color: var(--accent); }
  #plan-chat .msg .opt strong, #plan-chat .msg .opt span { display: block; }
  #chat-form { flex: none; display: grid; gap: 6px; padding: 10px 12px; border-top: 1px solid var(--line); }
  #chat-form textarea { font: inherit; color: inherit; background: var(--bg); border: 1px solid var(--line); border-radius: 6px; padding: 8px; min-height: 4.5em; resize: vertical; }
  #chat-form button[type="submit"] { justify-self: end; }
  .chip { display: flex; gap: 8px; align-items: center; justify-content: space-between; padding: 4px 8px; border-left: 2px solid var(--accent); background: var(--panel); }
  .chip > span { min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  #chat-error { margin: 0; color: var(--bad); }
  @media (min-width: 721px) { .chat-hidden #plan-chat { display: none; } }
  @media (min-width: 721px) and (max-width: 1500px) {
    #plan-page:not(.chat-hidden) #plan-body { flex-direction: column; align-items: stretch; }
    #plan-page:not(.chat-hidden) #plan-inspector { width: auto; }
  }
  @media (max-width: 720px) {
    #plan-tabs { justify-content: stretch; }
    #plan-tabs .tab { display: block; flex: 1; min-height: 44px; }
    #plan-tabs .tab.active { border-color: var(--accent); font-weight: 600; }
    #plan-tabs .toggle { display: none; }
    #plan-columns { position: relative; display: block; }
    #plan-chat { display: none; position: static; width: 100%; height: calc(100dvh - 130px); }
    .tab-chat #plan-chat { display: flex; }
    /* Hidden but still laid out: the graph fits itself to its size, which must not be zero. */
    .tab-chat #plan-root { position: absolute; inset: 0 0 auto 0; height: 0; overflow: hidden; visibility: hidden; }
    #plan-chat .msg .reply { min-height: 32px; padding: 4px 8px; }
  }
"#;

/// Times and the agent's status in the reader's own clock, links to a message, and a log that
/// follows new messages unless the reader has scrolled away from the end.
pub(crate) const SCRIPT: &str = r#"(function () {
  var AWAY_AFTER = 5 * 60 * 1000;
  // A wait ends within a minute, so an older one was cut off.
  var WAIT_ENDS = 70 * 1000;
  var NEAR_END = 60;
  var log = document.getElementById('chat-log');
  var follow = true;
  window.celTime = function (at) {
    var when = new Date(at), options = { hour: '2-digit', minute: '2-digit' };
    if (when.toDateString() !== new Date().toDateString()) { options.month = 'short'; options.day = 'numeric'; }
    return when.toLocaleString([], options);
  };
  window.celStatus = function (now, heard, waiting) {
    if (!heard) { return 'No agent has read this chat yet. Messages wait here for it.'; }
    if (waiting && now - heard < WAIT_ENDS) { return 'Listening for your reply'; }
    if (now - heard < AWAY_AFTER) { return 'Working. Reads messages between steps.'; }
    return 'Last heard from ' + window.celTime(heard) + '. It reads your messages when it is back.';
  };
  window.celWrite = function () {
    setTimeout(function () { document.getElementById('chat-text').focus(); });
  };
  window.celChatLink = function () {
    var id = location.hash.slice(1);
    if (!/^(m-|ask-|plan-chat$)/.test(id)) { return false; }
    follow = id === 'plan-chat';
    setTimeout(function () {
      var target = document.getElementById(id);
      if (target) { target.scrollIntoView({ block: 'nearest' }); }
    });
    return true;
  };
  function toEnd() { if (follow) { log.scrollTop = log.scrollHeight; } }
  log.addEventListener('scroll', function () {
    follow = log.scrollHeight - log.scrollTop - log.clientHeight < NEAR_END;
  });
  document.getElementById('chat-form').addEventListener('submit', function () { follow = true; });
  new MutationObserver(toEnd).observe(log, { childList: true });
  new ResizeObserver(toEnd).observe(log);
  toEnd();
})();"#;

/// What the panel shows besides the plan itself.
#[derive(Default)]
pub(crate) struct ChatView {
    pub references: Resolved,
    pub agent: Option<AgentPresence>,
}

/// The signals of the panel, for a page that opens on it.
pub(crate) fn signals() -> Value {
    json!({
        "chatText": "", "chatNode": "", "chatReply": 0,
        "_quote": "", "_auto": false, "_sendFailed": false,
        "_tab": "plan", "_chatHidden": false, "_now": 0,
    })
}

/// The signals after a message is stored: an empty box, aimed at the one question still open.
pub(crate) fn sent_signals(plan: &Plan) -> Value {
    let (reply, node, quote) = match only_ask(plan) {
        Some(Ask { node, message: Some(message) }) => (message.id, "", excerpt(question(node))),
        Some(Ask { node, message: None }) => (0, node.id.as_str(), excerpt(question(node))),
        None => (0, "", String::new()),
    };
    json!({
        "chatText": "", "chatNode": node, "chatReply": reply, "_quote": quote, "_auto": !quote.is_empty(),
    })
}

/// The address that leads to the diagram element `node`, seen on `layer` when that is given.
pub(crate) fn open_href(base: &Base, node: &Id, layer: Option<&str>) -> String {
    let layer = layer.map_or_else(String::new, |layer| format!("?{LAYER_PARAM}={}", percent_encode(layer)));
    base.url(&format!("{OPEN_ROUTE}{}{layer}", percent_encode(node.as_str())))
}

fn step_href(base: &Base, plan: &str, step: &PlanNodeId) -> String {
    format!("{}?{STEP_PARAM}={}", plan_href(base, plan), percent_encode(step.as_str()))
}

/// `text` for a place that holds no links: a reference reads as the name it holds.
pub(crate) fn plain(text: &str) -> String {
    pieces(text)
        .into_iter()
        .map(|piece| match piece {
            Piece::Text(text) | Piece::Url(text) | Piece::Code(text) => text.to_owned(),
            Piece::Mention(mention) => mention_name(&mention),
        })
        .collect()
}

fn mention_name(mention: &Mention) -> String {
    match mention {
        Mention::Step { node, .. } => node.to_string(),
        Mention::Plan(name) | Mention::Release(name) => name.clone(),
        Mention::Node(id) => id.to_string(),
    }
}

fn excerpt(text: &str) -> String {
    clip(&plain(text).split_whitespace().collect::<Vec<_>>().join(" "), QUOTE_CLIP_CHARS)
}

/// A step the person has to answer, with the message that asks; a question can outlive its message.
struct Ask<'a> {
    node: &'a PlanNode,
    message: Option<&'a PlanMessage>,
}

impl Ask<'_> {
    fn anchor(&self) -> String {
        self.message.map_or_else(|| format!("ask-{}", self.node.id), |message| format!("m-{}", message.id))
    }
}

fn question(node: &PlanNode) -> &str {
    node.blocker.as_deref().unwrap_or_default()
}

fn asks(plan: &Plan) -> Vec<Ask<'_>> {
    plan.blocked().into_iter().map(|node| Ask { node, message: plan.open_question(node) }).collect()
}

fn only_ask(plan: &Plan) -> Option<Ask<'_>> {
    let mut asks = asks(plan);
    if asks.len() == 1 { asks.pop() } else { None }
}

struct Panel<'a> {
    base: &'a Base,
    plan: &'a Plan,
    view: &'a ChatView,
}

/// The switch between the plan and its chat: two tabs on a phone, elsewhere one button that hides
/// the chat. Says how many questions wait, as the chat may be out of sight.
pub(crate) fn tabs(plan: &Plan) -> String {
    let waiting = plan.blocked().len();
    let count = if waiting == 0 { String::new() } else { format!(r#"<span class="count">{waiting} waiting</span>"#) };
    let tab = |name: &str, label: &str, count: &str| {
        format!(
            r#"<button type="button" class="tab" data-class="{{active: $_tab === '{name}'}}" data-attr="{{'aria-pressed': $_tab === '{name}' ? 'true' : 'false'}}" data-on:click="$_tab = '{name}'">{label}{count}</button>"#
        )
    };
    format!(
        r#"<nav id="plan-tabs" aria-label="Plan and chat">{}{}<button type="button" class="toggle" aria-controls="plan-chat" data-attr="{{'aria-expanded': $_chatHidden ? 'false' : 'true'}}" data-on:click="$_chatHidden = !$_chatHidden"><span data-text="$_chatHidden ? 'Show chat' : 'Hide chat'">Hide chat</span>{count}</button></nav>"#,
        tab("plan", "Plan", ""),
        tab("chat", "Chat", &count),
    )
}

/// The whole column.
pub(crate) fn panel(base: &Base, plan: &Plan, view: &ChatView) -> String {
    format!(
        r#"<aside id="plan-chat" aria-label="Chat with the agent">{}{}</aside>"#,
        live(base, plan, view),
        form(base, &plan.name)
    )
}

/// The part of the column a live update morphs.
pub(crate) fn live(base: &Base, plan: &Plan, view: &ChatView) -> String {
    let panel = Panel { base, plan, view };
    let asks = asks(plan);
    let waiting = match asks.as_slice() {
        [first, _, ..] => format!(
            r##"<p id="chat-waiting">{} questions waiting on you. <a href="#{}">Go to the first</a></p>"##,
            asks.len(),
            esc(&first.anchor())
        ),
        _ => String::new(),
    };
    let mut log: String = plan.messages.iter().map(|message| panel.message(message)).collect();
    log.extend(asks.iter().filter(|ask| ask.message.is_none()).map(|ask| panel.unlogged_ask(ask)));
    if log.is_empty() {
        r#"<p class="empty">Nothing here yet. Write to the agent below. Its questions for you will show up here too.</p>"#
            .clone_into(&mut log);
    }
    format!(
        r#"<div id="chat-live"><div id="chat-head"><h2>Chat</h2>{status}{aim}</div>{waiting}<div id="chat-log" role="log" aria-label="Messages" tabindex="0">{log}</div></div>"#,
        status = panel.status(),
        aim = aim(only_ask(plan).as_ref()),
    )
}

/// Aims an empty chat box at the only open question, and lets go of it once it is answered. Runs
/// when the page opens and each time the question changes, never while the person is writing.
fn aim(ask: Option<&Ask<'_>>) -> String {
    let (quote, set) = match ask {
        Some(ask) => {
            let (reply, node) = match ask.message {
                Some(message) => (message.id, ""),
                None => (0, ask.node.id.as_str()),
            };
            (
                excerpt(question(ask.node)),
                format!(
                    "($_auto || ($chatReply === 0 && $chatNode === '')) && ($chatReply = {reply}, $chatNode = '{node}', $_quote = el.dataset.quote, $_auto = true)"
                ),
            )
        }
        None => (String::new(), "$_auto && ($chatReply = 0, $chatNode = '', $_quote = '', $_auto = false)".to_owned()),
    };
    format!(
        r#"<span id="chat-aim" hidden data-quote="{}" data-init="{}"></span>"#,
        esc(&quote),
        esc(&format!("$chatText.trim() === '' && {set}"))
    )
}

fn form(base: &Base, plan_name: &str) -> String {
    let clear = "$chatReply = 0; $chatNode = ''; $_quote = ''; $_auto = false";
    let fetched = "evt.detail.el === el && (evt.detail.type === 'started' && ($_sendFailed = false), (evt.detail.type === 'error' || evt.detail.type === 'retries-failed') && ($_sendFailed = true))";
    let enter = "(evt.key === 'Enter' && !evt.shiftKey && !evt.isComposing) && (evt.preventDefault(), $chatText.trim() !== '' && el.form.requestSubmit())";
    format!(
        r#"<form id="chat-form" data-on:submit__prevent="@post('{route}/messages')" data-on:datastar-fetch="{fetched}"><div class="chip" data-show="$chatReply !== 0 || $chatNode !== ''" style="display:none"><span><span data-text="$chatReply !== 0 ? 'Replying to: ' : 'About: '"></span><span data-text="$_quote"></span></span><button type="button" aria-label="Write about something else" data-on:click="{clear}">&times;</button></div><textarea id="chat-text" data-bind:chat-text maxlength="{MAX_MESSAGE_CHARS}" placeholder="Write to the agent" aria-label="Message to the agent" data-on:keydown="{enter}"></textarea><p id="chat-error" role="alert" data-show="$_sendFailed" style="display:none">Your message was not sent. It is still in the box, so you can try again.</p><button type="submit" data-attr:disabled="$chatText.trim() === ''">Send</button></form>"#,
        route = esc(&plan_href(base, plan_name)),
        fetched = esc(fetched),
        enter = esc(enter),
    )
}

/// Aims the chat box at a step and brings the chat into view, from the foot of the step's details.
pub(crate) fn write_about_button(node: &PlanNode) -> String {
    format!(
        r#"<div class="step-actions"><button type="button" class="write-about" data-quote="{}" data-on:click="$chatNode = '{}'; $chatReply = 0; {TAKE_AIM}">Ask the agent about this step</button></div>"#,
        esc(&excerpt(&node.title)),
        esc(node.id.as_str())
    )
}

/// What every button that aims the chat box does after setting what it is aimed at.
const TAKE_AIM: &str = "$_quote = el.dataset.quote; $_auto = false; $_tab = 'chat'; $_chatHidden = false; celWrite()";

impl Panel<'_> {
    fn status(&self) -> String {
        if self.plan.is_complete() {
            return r#"<span class="muted">This plan is finished.</span>"#.to_owned();
        }
        let spoke = self.plan.messages.iter().rev().find(|m| m.author == Author::Agent).map(|m| m.at);
        let looked = self.view.agent.map(|agent| agent.heard_at);
        let heard = spoke.max(looked).unwrap_or(0);
        let waiting = self.view.agent.is_some_and(|agent| agent.waiting);
        // `$_now` is read only so that its tick redraws this: a sign of life that came in since the
        // last tick must be judged against the clock itself.
        format!(
            r#"<span class="muted" id="chat-status" role="status" data-text="($_now, celStatus(Date.now(), {heard}, {waiting}))"></span>"#
        )
    }

    fn message(&self, message: &PlanMessage) -> String {
        let id = message.id;
        let (class, mark) = match (message.author, message.id > self.plan.agent_read) {
            (Author::User, true) => ("user", "<span>sent, not read yet</span>"),
            (Author::User, false) => ("user", "<span>seen</span>"),
            (Author::Agent, _) => ("agent", ""),
        };
        let quote = message.reply_to.map_or_else(String::new, |earlier| self.quote(earlier));
        let node = message.node.as_ref().and_then(|node| self.plan.node(node));
        let meta = format!(
            r#"<div class="meta"><span data-text="celTime({at})"></span>{mark}<button type="button" class="reply" data-quote="{quoted}" data-on:click="$chatReply = {id}; $chatNode = ''; {TAKE_AIM}">Reply</button></div>"#,
            at = message.at,
            quoted = esc(&excerpt(&message.text)),
        );
        if let Some(node) = node.filter(|_| message.asks) {
            let open = self.plan.open_question(node).is_some_and(|open| open.id == id);
            let outcome = if open { self.options(node) } else { self.outcome(message, node) };
            return self.ask_card(&format!("m-{id}"), node, &message.text, open, &format!("{outcome}{meta}"));
        }
        let about = node.filter(|_| message.reply_to.is_none()).map_or_else(String::new, |node| {
            format!(r#"<div class="who">About {}</div>"#, self.step_link(&node.id, &node.title))
        });
        format!(
            r#"<article id="m-{id}" class="msg {class}">{quote}{about}<div class="text">{text}</div>{meta}</article>"#,
            text = self.text(&message.text)
        )
    }

    /// The question of a step whose message has left the chat, or was never in it.
    fn unlogged_ask(&self, ask: &Ask<'_>) -> String {
        let node = ask.node;
        let answer = format!(
            r#"{}<div class="meta"><button type="button" class="reply" data-quote="{}" data-on:click="$chatReply = 0; $chatNode = '{}'; {TAKE_AIM}">Reply</button></div>"#,
            self.options(node),
            esc(&excerpt(question(node))),
            esc(node.id.as_str())
        );
        self.ask_card(&ask.anchor(), node, question(node), true, &answer)
    }

    fn ask_card(&self, anchor: &str, node: &PlanNode, text: &str, open: bool, rest: &str) -> String {
        // The attributes the page's notification script counts.
        let blocker = if open {
            format!(
                r#" data-blocker="{}" data-question="{}""#,
                esc(&format!("{}/{}", self.plan.name, node.id)),
                esc(&plain(text))
            )
        } else {
            String::new()
        };
        format!(
            r#"<article id="{anchor}" class="msg agent asks{open}"{blocker}><div class="who">{label} &middot; {step}</div><div class="text">{text}</div>{rest}</article>"#,
            anchor = esc(anchor),
            open = if open { " open" } else { "" },
            label = if node.kind == PlanNodeKind::Decision { "Your decision" } else { "Question for you" },
            step = self.step_link(&node.id, &node.title),
            text = self.text(text),
        )
    }

    fn options(&self, node: &PlanNode) -> String {
        if !is_open_decision(node) {
            return String::new();
        }
        node.options
            .iter()
            .map(|option| {
                let description = if option.description.is_empty() {
                    String::new()
                } else {
                    format!("<span>{}</span>", esc(&option.description))
                };
                format!(
                    r#"<button type="button" class="opt" data-on:click="{}"><strong>{}</strong>{description}</button>"#,
                    esc(&format!("@post('{}')", decide_href(self.base, self.plan, node, option))),
                    esc(&option.label)
                )
            })
            .collect()
    }

    /// How a question that is no longer open was settled.
    fn outcome(&self, asked: &PlanMessage, node: &PlanNode) -> String {
        let answers = || self.plan.messages.iter().filter(|m| m.reply_to == Some(asked.id));
        let picked = answers()
            .find_map(|m| m.picked.as_ref())
            .and_then(|picked| node.options.iter().find(|option| &option.id == picked));
        if let Some(option) = picked {
            return format!(r#"<p class="outcome">You chose {}</p>"#, esc(&option.label));
        }
        match answers().find(|m| m.question.is_some()) {
            Some(answer) => format!(r##"<p class="outcome"><a href="#m-{}">Answered below</a></p>"##, answer.id),
            None => r#"<p class="outcome muted">No longer waiting for an answer</p>"#.to_owned(),
        }
    }

    fn quote(&self, earlier: u64) -> String {
        match self.plan.message(earlier) {
            Some(message) => format!(
                r##"<a class="quote" href="#m-{earlier}">{}: {}</a>"##,
                match message.author {
                    Author::User => "You",
                    Author::Agent => "Agent",
                },
                esc(&excerpt(&message.text))
            ),
            None => r#"<span class="quote">An earlier message that is no longer kept</span>"#.to_owned(),
        }
    }

    /// A step of this plan: shows it beside the chat, and still opens in a new tab when asked to.
    fn step_link(&self, step: &PlanNodeId, label: &str) -> String {
        let show = format!(
            "evt.ctrlKey || evt.metaKey || evt.shiftKey || (evt.preventDefault(), ${SELECTED_SIGNAL} = '{step}', $_tab = 'plan')"
        );
        format!(
            r#"<a href="{}" data-on:click="{}">{}</a>"#,
            esc(&step_href(self.base, &self.plan.name, step)),
            esc(&show),
            esc(label)
        )
    }

    fn text(&self, text: &str) -> String {
        pieces(text)
            .into_iter()
            .map(|piece| {
                let target = self.view.references.target(&piece);
                match piece {
                    Piece::Text(text) => esc(text),
                    Piece::Url(url) => {
                        format!(r#"<a href="{0}" target="_blank" rel="noopener noreferrer">{0}</a>"#, esc(url))
                    }
                    Piece::Code(code) => match target {
                        Some(target) => format!("<code>{}</code>", self.target_link(target, Some(code))),
                        None => format!("<code>{}</code>", esc(code)),
                    },
                    Piece::Mention(mention) => match target {
                        Some(target) => self.target_link(target, None),
                        None => format!(
                            r#"<span class="gone" title="No longer exists">{}</span>"#,
                            esc(&mention_name(&mention))
                        ),
                    },
                }
            })
            .collect()
    }

    /// A link to `target`, reading `label` or else the target's own title.
    fn target_link(&self, target: &Target, label: Option<&str>) -> String {
        let (href, title, hint) = match target {
            Target::Step { plan, step, title, .. } if plan == &self.plan.name => {
                return self.step_link(step, label.unwrap_or(title));
            }
            Target::Step { plan, step, title, status } => {
                (step_href(self.base, plan, step), title, format!("Step of plan {plan}, {}", status_label(*status)))
            }
            Target::Plan { plan, title } => (plan_href(self.base, plan), title, "Plan".to_owned()),
            Target::Release { release, title } => {
                (self.base.url(&format!("{RELEASES_ROUTE}/{}", percent_encode(release))), title, "Release".to_owned())
            }
            Target::Node { node, name, kind, layer, .. } => {
                let on = layer.as_ref().map_or_else(String::new, |layer| format!(", on layer {layer}"));
                (open_href(self.base, node, layer.as_deref()), name, format!("{kind} in the diagram{on}"))
            }
        };
        format!(r#"<a href="{}" title="{}">{}</a>"#, esc(&href), esc(&hint), esc(label.unwrap_or(title)))
    }
}
