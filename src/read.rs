//! `mmsend read`: the latest messages with one person, group or channel, both sides,
//! so whoever acts next (often an AI agent) can see what was said before deciding.
//! Or, given a message's link or id, that message and what was said around it.
//!
//! Any message the account can see will do: its id is random, so whoever has one was
//! given it, and the server checks the account may read it.

use std::collections::{HashMap, HashSet};

use clap::error::ErrorKind;
use clap::{ArgAction, ArgGroup, Parser};
use reqwest::Url;

use crate::api::{self, POSTS_PER_PAGE, Post, PostsFrom};
use crate::cli::{
    EXIT_USAGE, Failure, TargetArgs, login_failure, parse_target, session_failure, summarize_text, usage_failure,
    with_retries,
};
use crate::install::COMMAND_NAME;
use crate::replies::{SYSTEM_POST_PREFIX, checked_post_id, fetch_post, in_order, save_attachment};
use crate::session::Session;
use crate::store;
use crate::subcommands::HELP_TEMPLATE;
use crate::target::Target;

pub const READ: &str = "read";

const DEFAULT_LIMIT: u16 = 20;
/// One page from the server: more than enough to catch up before answering.
const MAX_LIMIT: usize = POSTS_PER_PAGE;
/// What comes before the id in a message's link: `https://host/<team>/pl/<id>`.
const LINK_MARKER: &str = "pl";
/// How the user's own messages are shown, here and in a --reply dry run.
pub(crate) const ME_LABEL: &str = "我";

#[derive(Parser)]
#[command(
    name = "mmsend read",
    about = "列出與某人、群組或頻道最近的訊息（雙方的都列，由舊到新），附件下載到暫存資料夾。\n\
             指定一則訊息時，列出那則與前後的訊息；在頻道的討論串裡則列出討論串。",
    override_usage = "mmsend read --user <帳號> [--limit <則數>]\n  \
                      mmsend read --to <別名> | --group <帳號,帳號> | --channel <團隊/頻道>\n  \
                      mmsend read <訊息連結>",
    help_template = HELP_TEMPLATE,
    no_binary_name = true,
    disable_help_flag = true,
    group(ArgGroup::new("what").required(true).args(["message", "user", "to", "channel", "group"]))
)]
struct ReadArgs {
    /// 要看的那則：在 Mattermost 對訊息選「複製連結」得到的網址，或訊息 ID
    #[arg(value_name = "訊息連結")]
    message: Option<String>,

    /// 與這個帳號的私訊
    #[arg(long, value_name = "帳號")]
    user: Option<String>,

    /// 與這個別名的對話
    #[arg(long, value_name = "別名")]
    to: Option<String>,

    /// 這個頻道，例如 dev/town-square
    #[arg(long, value_name = "團隊/頻道")]
    channel: Option<String>,

    /// 這個群組，例如 alice,bob
    #[arg(long, value_name = "帳號,帳號")]
    group: Option<String>,

    /// 列出幾則（預設 20，最多 200）
    #[arg(long, value_name = "則數", default_value_t = DEFAULT_LIMIT, hide_default_value = true,
          value_parser = clap::value_parser!(u16).range(1..=MAX_LIMIT as i64))]
    limit: u16,

    /// 顯示說明
    #[arg(short = 'h', long, action = ArgAction::Help)]
    help: Option<bool>,
}

pub fn read() -> Result<String, Failure> {
    let args = match ReadArgs::try_parse_from(std::env::args_os().skip(2)) {
        Ok(args) => args,
        Err(e) if e.kind() == ErrorKind::DisplayHelp => return Ok(e.render().to_string()),
        Err(e) => {
            let problem = match e.kind() {
                ErrorKind::MissingRequiredArgument | ErrorKind::ArgumentConflict => {
                    "請指定要讀哪個對話，擇一：--user / --to / --channel / --group，或一則訊息的連結".to_owned()
                }
                // --limit is the only argument with a value check.
                ErrorKind::ValueValidation | ErrorKind::InvalidValue => format!("--limit 請指定 1 到 {MAX_LIMIT} 的則數"),
                _ => return Err(usage_failure(&e)),
            };
            return Err(Failure::new(EXIT_USAGE, format!("{problem}\n請執行 mmsend read -h 查看說明")));
        }
    };
    let limit = usize::from(args.limit);
    if let Some(message) = &args.message {
        return read_around(message, limit);
    }
    let target = parse_target(&TargetArgs {
        user: args.user,
        channel: args.channel,
        group: args.group,
        to: args.to,
        channel_id: None,
    })?;
    let mut session = Session::load().map_err(login_failure)?;
    let me = session.config.user_id.clone();
    let recipient = with_retries(|| target.look_up(&mut session)).map_err(|e| session_failure(e, &target))?;
    let channel_id = with_retries(|| recipient.channel_id(&mut session)).map_err(|e| session_failure(e, &target))?;
    let list = with_retries(|| session.call(|c| c.channel_posts(&channel_id, PostsFrom::Newest, 0)))
        .map_err(|e| session_failure(e, &target))?;
    // The page also carries the thread starters of its replies, older ones included.
    let starters = summaries(list.posts.values());
    let posts = latest(in_order(list).collect(), limit);
    if posts.is_empty() {
        return Ok(format!("與 {} 還沒有任何訊息", recipient.label));
    }
    let title = format!("與 {} 最近 {} 則訊息（由舊到新）：", recipient.label, posts.len());
    Ok(render(&mut session, title, &posts, None, &starters, &channel_id, &me))
}

/// The message a link or id names, and what was said around it.
fn read_around(message: &str, limit: usize) -> Result<String, Failure> {
    let mut session = Session::load().map_err(login_failure)?;
    let me = session.config.user_id.clone();
    let post_id = post_id_of(message, &session.config.server_url)?;
    let post = fetch_post(&mut session, &post_id)?;
    let channel_id = post.channel_id.clone();
    let root_id = post.root_id.clone();
    let channel = with_retries(|| session.call(|c| c.channel(&channel_id))).map_err(login_failure)?;
    let target = with_retries(|| Target::of_channel(&mut session, &channel)).map_err(login_failure)?;
    let recipient = with_retries(|| target.look_up(&mut session)).map_err(|e| session_failure(e, &target))?;

    let mut lists = Vec::new();
    // In a channel, what surrounds a message is mostly other conversations; its own is
    // the thread.
    if !matches!(channel.kind.as_str(), api::CHANNEL_DIRECT | api::CHANNEL_GROUP) {
        let root = if root_id.is_empty() { &post_id } else { &root_id };
        let thread = with_retries(|| session.call(|c| c.thread(root))).map_err(login_failure)?;
        if thread.order.len() > 1 {
            lists.push(thread);
        }
    }
    let in_thread = !lists.is_empty();
    if !in_thread {
        for from in [PostsFrom::Before(&post_id), PostsFrom::After(&post_id)] {
            lists.push(
                with_retries(|| session.call(|c| c.channel_posts(&channel_id, from, 0))).map_err(login_failure)?,
            );
        }
    }
    let mut starters = summaries(lists.iter().flat_map(|list| list.posts.values()).chain([&post]));
    let mut posts: Vec<Post> = lists.into_iter().flat_map(in_order).filter(|other| other.id != post_id).collect();
    posts.push(post);
    let found = posts.len();
    let mut posts = around(posts, &post_id, limit);
    // The question a thread reply answers, whole, however long ago it was asked.
    if !root_id.is_empty() && !posts.iter().any(|post| post.id == root_id) {
        let root = fetch_post(&mut session, &root_id)?;
        starters.extend(summaries([&root]));
        posts.insert(0, root);
    }

    let what = match (in_thread, posts.len()) {
        (true, shown) if shown < found => format!("它的討論串（全部 {found} 則，列出 {shown} 則"),
        (true, shown) => format!("它的討論串（共 {shown} 則"),
        (false, shown) => format!("前後的訊息（共 {shown} 則"),
    };
    // The arguments too: answering or reacting to it takes them.
    let title = format!("與 {}（{}）的對話，指定的那則與{what}，由舊到新）：", recipient.label, target.cli_args());
    Ok(render(&mut session, title, &posts, Some(&post_id), &starters, &channel_id, &me))
}

/// Takes the link Mattermost copies, or the id alone. A link to another server is
/// refused: its id means nothing on this one.
fn post_id_of(message: &str, server_url: &str) -> Result<String, Failure> {
    let message = message.trim();
    if !message.contains('/') {
        return checked_post_id(message);
    }
    let not_a_link = || {
        Failure::new(
            EXIT_USAGE,
            format!("「{message}」不是訊息連結：請在 Mattermost 對那則訊息選「複製連結」，網址裡會有 /{LINK_MARKER}/"),
        )
    };
    let link = Url::parse(message).map_err(|_| not_a_link())?;
    if Url::parse(server_url).is_ok_and(|server| server.origin() != link.origin()) {
        return Err(Failure::new(
            EXIT_USAGE,
            format!("「{message}」是另一台伺服器的連結：目前登入的是 {}", server_url.trim_end_matches('/')),
        ));
    }
    let path: Vec<&str> = link.path().split('/').filter(|part| !part.is_empty()).collect();
    match path.as_slice() {
        [.., LINK_MARKER, id] => checked_post_id(id),
        _ => Err(not_a_link()),
    }
}

/// Who wrote each post and how it starts, by id: says what a thread reply answers.
fn summaries<'a>(posts: impl IntoIterator<Item = &'a Post>) -> HashMap<String, (String, String)> {
    posts
        .into_iter()
        .map(|post| (post.id.clone(), (post.user_id.clone(), summarize_text(&post.message))))
        .collect()
}

/// `limit` posts people wrote, oldest first, with this one in the middle; close to
/// either end of the conversation, the other side fills up.
fn around(mut posts: Vec<Post>, post_id: &str, limit: usize) -> Vec<Post> {
    posts.retain(|post| post.id == post_id || !post.kind.starts_with(SYSTEM_POST_PREFIX));
    posts.sort_by_key(|post| post.create_at);
    let position = posts.iter().position(|post| post.id == post_id).unwrap_or_default();
    let start = position.saturating_sub(limit / 2).min(posts.len().saturating_sub(limit));
    posts.into_iter().skip(start).take(limit).collect()
}

/// The newest `limit` posts people wrote, oldest first.
fn latest(mut posts: Vec<Post>, limit: usize) -> Vec<Post> {
    posts.retain(|post| !post.kind.starts_with(SYSTEM_POST_PREFIX));
    posts.sort_by_key(|post| post.create_at);
    let skip = posts.len().saturating_sub(limit);
    posts.split_off(skip)
}

/// `pointed_at`: the post a link or id named, marked among the others.
fn render(
    session: &mut Session,
    title: String,
    posts: &[Post],
    pointed_at: Option<&str>,
    starters: &HashMap<String, (String, String)>,
    channel_id: &str,
    me: &str,
) -> String {
    let ids: Vec<String> = posts
        .iter()
        .flat_map(|post| {
            let reactors = post.metadata.reactions.iter().map(|r| r.user_id.clone());
            let starter = starters.get(&post.root_id).map(|(user_id, _)| user_id.clone());
            std::iter::once(post.user_id.clone()).chain(reactors).chain(starter)
        })
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    // Without names everything still reads; only who is shown by id.
    let names: HashMap<String, String> = with_retries(|| session.call(|c| c.users_by_ids(&ids)))
        .map(|users| users.into_iter().map(|user| (user.id.clone(), user.label())).collect())
        .unwrap_or_default();
    let name = |id: &str| {
        if id == me { ME_LABEL.to_owned() } else { names.get(id).cloned().unwrap_or_else(|| id.to_owned()) }
    };

    // One folder per conversation, emptied each time, so reading again does not pile up copies.
    let folder = std::env::temp_dir().join(format!("{COMMAND_NAME}-read")).join(channel_id);
    let _ = std::fs::remove_dir_all(&folder);
    let mut taken = HashSet::new();

    let mut blocks = vec![title];
    for post in posts {
        // Indented, so a line someone wrote cannot pass for one of these headers.
        // The id is what `mmsend --reply` takes to answer this message.
        let mut notes = vec![format!("訊息 ID：{}", post.id)];
        if pointed_at == Some(post.id.as_str()) {
            notes.insert(0, "★ 指定的那則".to_owned());
        }
        if !post.root_id.is_empty() {
            notes.push(match starters.get(&post.root_id) {
                Some((starter, summary)) if !summary.is_empty() => format!("回覆 {} 的「{summary}」", name(starter)),
                Some((starter, _)) => format!("回覆 {} 的訊息", name(starter)),
                None => "討論串回覆".to_owned(),
            });
        }
        let header = format!("{} {}（{}）", store::local_time(post.create_at), name(&post.user_id), notes.join("；"));
        let mut lines = vec![header];
        lines.extend(post.message.lines().map(|line| format!("  {line}")));
        for file in &post.metadata.files {
            lines.push(match save_attachment(session, &folder, file, &mut taken) {
                Ok(path) => format!("  附件：{}", path.display()),
                Err(problem) => format!("  附件「{}」下載失敗：{problem}", file.name),
            });
        }
        let reactions: Vec<String> = post
            .metadata
            .reactions
            .iter()
            .map(|reaction| format!("{} :{}:", name(&reaction.user_id), reaction.emoji_name))
            .collect();
        if !reactions.is_empty() {
            lines.push(format!("  表情回應：{}", reactions.join("、")));
        }
        blocks.push(lines.join("\n"));
    }
    blocks.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_messages_people_wrote_come_oldest_first() {
        let post = |id: &str, create_at: i64, kind: &str| Post {
            id: id.into(),
            create_at,
            kind: kind.into(),
            ..Default::default()
        };
        // The server sends newest first.
        let posts = vec![
            post("d", 40, ""),
            post("joined", 30, "system_join_channel"),
            post("c", 20, ""),
            post("b", 10, ""),
            post("a", 5, ""),
        ];
        let ids: Vec<String> = latest(posts, 3).into_iter().map(|post| post.id).collect();
        assert_eq!(ids, ["b", "c", "d"]);
    }

    #[test]
    fn a_message_is_named_by_its_link_on_this_server_or_its_id() {
        const ID: &str = "ykt8phtqe78f3p9erz43raxauh";
        let id_of = |message: &str| post_id_of(message, "https://chat.example.com/").ok();
        assert_eq!(id_of(&format!(" https://chat.example.com/dev/pl/{ID} ")).as_deref(), Some(ID));
        assert_eq!(id_of(ID).as_deref(), Some(ID));
        assert_eq!(id_of(&format!("https://elsewhere.example.com/dev/pl/{ID}")), None);
        assert_eq!(id_of("https://chat.example.com/dev/channels/town-square"), None);
        assert_eq!(id_of("https://chat.example.com/dev/pl/"), None);
    }

    #[test]
    fn the_message_asked_for_is_always_among_those_shown() {
        let shown = |id: &str, limit: usize| -> String {
            let posts = "abcdefg"
                .chars()
                .zip(1..)
                .map(|(id, create_at)| Post { id: id.into(), create_at, ..Default::default() })
                .collect();
            around(posts, id, limit).into_iter().map(|post| post.id).collect()
        };
        assert_eq!(shown("d", 3), "cde");
        assert_eq!(shown("a", 3), "abc");
        assert_eq!(shown("g", 3), "efg");
        assert_eq!(shown("e", 1), "e");
        assert_eq!(shown("b", 200), "abcdefg");
    }
}
