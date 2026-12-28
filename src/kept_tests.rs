//! What is kept about the user: the model is told their preferences once, what they say about them is worked in from their own words alone,
//! and what they did can be looked up.
use super::*;
use crate::chatgpt::tests::server;
use crate::memory::Memory;
use std::sync::Mutex;

fn with_memory(r: &mut Rig) -> Memory {
    let m = Memory::at(&r.dir.join("kept"), 7);
    r.a.kept = Kept::new(Some(m.clone()));
    let case = &mut Arc::make_mut(&mut r.a.vision).case;
    (case.memory, case.records) = (true, true);
    m
}

/// An answer to the question about the user's wishes.
fn change(add: &[&str], remove: &[usize]) -> (u16, String) {
    let args = json!({"remove": remove, "add": add}).to_string();
    let all = [
        json!({"type": "response.function_call_arguments.done", "item_id": "f", "arguments": args}),
        json!({"type": "response.completed", "response": {"service_tier": "default", "usage": {"input_tokens": 300, "output_tokens": 20}}}),
    ];
    (200, all.iter().map(|e| format!("event: x\ndata: {e}\n\n")).collect())
}

/// Somebody who answers these questions, one answer after the other, and what they were asked.
async fn clerk(r: &mut Rig, answers: Vec<(u16, String)>) -> Arc<Mutex<Vec<Value>>> {
    let asked = Arc::new(Mutex::new(vec![]));
    let (all, answers) = (asked.clone(), Mutex::new(VecDeque::from(answers)));
    let url = server(move |q| {
        let body: Value = serde_json::from_str(q.split_once("\r\n\r\n").unwrap().1).unwrap();
        // the questions about the screen find nobody
        if body["tools"][0]["name"] != "change" {
            return (500, String::new());
        }
        all.lock().unwrap().push(body);
        answers.lock().unwrap().pop_front().unwrap_or((500, String::new()))
    })
    .await;
    r.with_model(url, None);
    asked
}

/// The user stops talking, and what they want is worked in.
async fn work_in(r: &mut Rig) {
    r.silence(1300);
    let t0 = Instant::now();
    while r.a.kept.pending() {
        assert!(t0.elapsed() < Duration::from_secs(8), "it never came\n{}", r.written());
        tokio::time::sleep(Duration::from_millis(5)).await;
        while let Ok(e) = r._ev.try_recv() {
            if matches!(e, Ev::Wishes(_)) {
                r.a.on(e);
            }
        }
    }
}

#[tokio::test]
async fn preferences_are_told_once_and_again_when_they_change() {
    let mut r = rig("preferences");
    let m = with_memory(&mut r);
    m.set_preferences("少说话\n以后别开 Edge").unwrap();
    let click = |x: i32| vec![("click", json!({"x": x, "y": 20}))];
    let mut q = r.on_a_line(rules(vec![("算一加一", click(10)), ("", click(30)), ("", click(50)), ("", click(70))])).await;
    r.hear("算一加一", 0.9, 0.9);
    r.until("the first step", |r| r.a.task.steps.len() == 1 && r.asked() == Some("next step")).await;
    let first = texts(&q.recv().await.unwrap());
    assert!(first.starts_with("The user's own preferences, for everything you do:\n- 少说话\n- 以后别开 Edge\n"), "{first}");
    let second = q.recv().await.unwrap();
    assert!(second["previous_response_id"].is_string() && !texts(&second).contains("preferences"), "{}", texts(&second));
    m.set_preferences("多说几句").unwrap();
    r.until("the third step", |r| r.a.task.steps.len() == 3).await;
    let mut news = String::new();
    while !news.contains("only these count:\n- 多说几句\n") {
        let next = tokio::time::timeout(Duration::from_secs(5), q.recv()).await.expect("it is told about the change").unwrap();
        news = texts(&next);
        assert!(!news.contains("少说话"));
    }
    // none is something to be told, too
    assert_eq!(r.a.preferences_news("多说几句"), "");
    m.set_preferences("").unwrap();
    r.a.look_up_what_is_kept();
    assert!(r.a.preferences_news("多说几句").contains("no longer count") && r.a.preferences_text().is_empty() && r.a.preferences_news("").is_empty());
}

#[tokio::test]
async fn a_wish_is_taken_from_the_words_of_the_user_alone() {
    let mut r = rig("wish");
    let m = with_memory(&mut r);
    m.set_preferences("少说话").unwrap();
    // the first try fails
    let asked = clerk(&mut r, vec![(500, String::new()), change(&["不要开 Edge"], &[]), change(&["多说几句"], &[1])]).await;
    r.hear("以后别开 Edge，打开计算器", 0.9, 0.9);
    let id = r.flight();
    r.reply(id, Action::Remember);
    r.a.on_tick();
    assert!(asked.lock().unwrap().is_empty() && r.a.kept.pending(), "the user may not be through");
    r.reply(id, Action::OpenApp { name: "计算器".into() });
    assert_eq!(r.presses(), ["open_app(\"计算器\")"], "the work does not wait for it");
    r.done(true);
    work_in(&mut r).await;
    assert_eq!(m.preferences(), "少说话\n不要开 Edge");
    {
        let all = asked.lock().unwrap();
        assert_eq!(all.len(), 2);
        let q = &all[1];
        assert_eq!(q["input"], "现在的偏好：\n1. 少说话\n\n用户刚才说的：\n以后别开 Edge，打开计算器", "no picture, and nothing of what stands on the screen");
        assert_eq!((q["tool_choice"].as_str(), q["tools"].as_array().unwrap().len()), (Some("required"), 1));
    }
    assert!(r.log().contains("remember -> ok"), "{}", r.log());
    // the model says it twice about the same words
    let id = r.flight();
    r.reply(id, Action::Remember);
    work_in(&mut r).await;
    assert_eq!(asked.lock().unwrap().len(), 2);
    // new words: those from before help to understand them
    r.hear("算了，还是多说几句", 0.9, 0.9);
    let id = r.flight();
    r.reply(id, Action::Remember);
    work_in(&mut r).await;
    assert_eq!(m.preferences(), "不要开 Edge\n多说几句");
    let q = asked.lock().unwrap().last().unwrap()["input"].as_str().unwrap().to_string();
    assert!(q.contains("只帮你看懂后面的话：\n以后别开 Edge，打开计算器\n") && q.ends_with("用户刚才说的：\n算了，还是多说几句"), "{q}");
    let log = r.written();
    assert!(log.contains("\"wishes\"") && !log.contains("\"why\":\"wishes\""));
}

#[tokio::test]
async fn what_the_user_has_changed_meanwhile_is_not_overwritten() {
    let mut r = rig("wish-meanwhile");
    let m = with_memory(&mut r);
    m.set_preferences("少说话\n说人话").unwrap();
    let own = m.clone();
    let asked = clerk(&mut r, vec![change(&[], &[2]), change(&[], &[1])]).await;
    r.hear("以后不用说人话了", 0.9, 0.9);
    let id = r.flight();
    r.reply(id, Action::Remember);
    r.silence(1300);
    // the first line goes in the window while the question is under way
    own.set_preferences("说人话\n主动一点").unwrap();
    work_in(&mut r).await;
    assert_eq!(m.preferences(), "主动一点", "asked again about the lines as they are now");
    assert!(asked.lock().unwrap()[1]["input"].as_str().unwrap().contains("1. 说人话\n2. 主动一点"));
    // where nothing can be kept nobody is asked
    let mut r = rig("wish-nowhere");
    r.hear("以后少说话", 0.9, 0.9);
    let id = r.flight();
    r.reply(id, Action::Remember);
    assert!(!r.a.kept.pending() && r.log().contains("remember -> failed"));
}

#[tokio::test]
async fn a_task_that_is_over_is_written_down_and_can_be_looked_up() {
    let mut r = rig("records");
    let m = with_memory(&mut r);
    let today = chrono::Local::now().date_naive();
    assert_eq!(r.a.records_text(), "");
    r.hear("帮我把便宜的那家记下来", 0.9, 0.9);
    let id = r.flight();
    r.reply(id, Action::Task { name: Some("比较价格".into()), lasting: false });
    r.reply(id, Action::OpenApp { name: "记事本".into() });
    r.done(true);
    let id = r.flight();
    r.reply(id, Action::TakeNote { text: "第二家 30 元".into() });
    r.reply(id, Action::Type { text: "打进去的字".into() });
    r.done(true);
    let id = r.flight();
    r.answers(id, vec![Action::Reply { near: None, look: Look::default(), stay: Stay::Long, text: "最便宜的是第二家".into(), finished: true }]);
    r.a.stop_task("完成");
    let all = m.told(today, today, today);
    for there in ["The user said: 帮我把便宜的那家记下来.", "You called it: 比较价格.", "You opened: 记事本.", "You noted: 第二家 30 元.", "You answered: 最便宜的是第二家.", " 2 steps. It was finished."] {
        assert!(all.contains(there), "{there}\n{all}");
    }
    assert!(!all.contains("打进去的字"));
    // talk that was not for us is nobody's business
    r.hear("你晚上想吃什么", 0.1, 0.0);
    r.a.stop_task("非指令");
    assert!(!m.told(today, today, today).contains("晚上"));

    // asked about, it is looked up; nothing of it goes along before
    r.hear("我今天做了什么", 0.9, 0.9);
    assert_eq!(r.a.records_text(), format!("\npast_days has records of {today}."));
    let (id, day) = (r.flight(), today.to_string());
    r.answers(id, vec![Action::PastDays { from: day.clone(), to: day.clone() }]);
    assert_eq!(r.asked(), Some("looked back"));
    assert!(r.log().contains(&format!("past_days({day} to {day}) -> what the user did with you")) && r.log().contains("第二家"), "{}", r.log());
    let id = r.flight();
    r.answers(id, vec![Action::PastDays { from: "昨天".into(), to: day }]);
    assert!(r.log().contains("-> failed: write the days like 2026-12-26"));

    // cleared: neither there nor in what the next conversation begins with
    assert!(!r.a.past.is_empty());
    m.clear().unwrap();
    r.a.look_up_what_is_kept();
    assert!(r.a.past.is_empty() && r.a.records_text().is_empty() && !r.a.earlier().contains("第二家"));
}

/// Live opens programs without knowing what the user prefers.
#[tokio::test]
async fn with_preferences_live_alone_opens_nothing() {
    for (preferences, opens) in [("", true), ("我的浏览器是 Firefox", false)] {
        let mut r = rig("live-preferences");
        let m = with_memory(&mut r);
        let Hearing::Always { live, .. } = &mut r.a.hearing else { unreachable!() };
        live.apps = Arc::new(vec!["Google Chrome".into()]);
        m.set_preferences(preferences).unwrap();
        r.a.look_up_what_is_kept();
        r.a.on_heard("打开浏览器", 0);
        r.a.on_app("Google Chrome".into(), 0.95, 0.95);
        assert_eq!(!r.presses().is_empty(), opens, "{preferences}");
        assert_eq!(r.a.doubt, !opens, "somebody who knows them is asked instead");
    }
}
