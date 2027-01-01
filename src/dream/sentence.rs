//! What is expected as a sentence, in the language of the settings. Code writes it, so it says what is checked and nothing else.

use super::{Event, Form};

const WEEKDAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

struct Language {
    name: &'static str,
    message: &'static str,
    topic: &'static str,
    every_day: &'static str,
    weekdays: [&'static str; 7],
    /// Around a word.
    quotes: [&'static str; 2],
    comma: &'static str,
    and: &'static str,
    or: &'static str,
}

/// The first one stands in for what is not here.
const LANGUAGES: [Language; 7] = [
    Language {
        name: "en",
        message: "The user often writes {days} from {from} to {to}.",
        topic: "The user often writes about {words} {days} from {from} to {to}.",
        every_day: "every day",
        weekdays: [
            "on Mondays",
            "on Tuesdays",
            "on Wednesdays",
            "on Thursdays",
            "on Fridays",
            "on Saturdays",
            "on Sundays",
        ],
        quotes: ["\"", "\""],
        comma: ", ",
        and: " and ",
        or: " or ",
    },
    Language {
        name: "de",
        message: "Der Benutzer schreibt oft {days} von {from} bis {to} Uhr.",
        topic: "Der Benutzer schreibt oft {days} von {from} bis {to} Uhr über {words}.",
        every_day: "täglich",
        weekdays: ["montags", "dienstags", "mittwochs", "donnerstags", "freitags", "samstags", "sonntags"],
        quotes: ["„", "“"],
        comma: ", ",
        and: " und ",
        or: " oder ",
    },
    Language {
        name: "es",
        message: "El usuario escribe a menudo {days} de {from} a {to}.",
        topic: "El usuario escribe a menudo sobre {words} {days} de {from} a {to}.",
        every_day: "todos los días",
        weekdays: [
            "los lunes",
            "los martes",
            "los miércoles",
            "los jueves",
            "los viernes",
            "los sábados",
            "los domingos",
        ],
        quotes: ["«", "»"],
        comma: ", ",
        and: " y ",
        or: " o ",
    },
    Language {
        name: "fr",
        message: "L’utilisateur écrit souvent {days} de {from} à {to}.",
        topic: "L’utilisateur écrit souvent au sujet de {words} {days} de {from} à {to}.",
        every_day: "tous les jours",
        weekdays: ["le lundi", "le mardi", "le mercredi", "le jeudi", "le vendredi", "le samedi", "le dimanche"],
        quotes: ["« ", " »"],
        comma: ", ",
        and: " et ",
        or: " ou ",
    },
    Language {
        name: "it",
        message: "L’utente scrive spesso {days} dalle {from} alle {to}.",
        topic: "L’utente scrive spesso di {words} {days} dalle {from} alle {to}.",
        every_day: "ogni giorno",
        weekdays: ["il lunedì", "il martedì", "il mercoledì", "il giovedì", "il venerdì", "il sabato", "la domenica"],
        quotes: ["«", "»"],
        comma: ", ",
        and: " e ",
        or: " o ",
    },
    Language {
        name: "ja",
        message: "ユーザーは{days}の{from}から{to}によくメッセージを書きます。",
        topic: "ユーザーは{days}の{from}から{to}に{words}についてよくメッセージを書きます。",
        every_day: "毎日",
        weekdays: ["月曜日", "火曜日", "水曜日", "木曜日", "金曜日", "土曜日", "日曜日"],
        quotes: ["「", "」"],
        comma: "、",
        and: "と",
        or: "または",
    },
    Language {
        name: "zh",
        message: "用户经常在{days}的{from}到{to}写消息。",
        topic: "用户经常在{days}的{from}到{to}写关于{words}的消息。",
        every_day: "每天",
        weekdays: ["星期一", "星期二", "星期三", "星期四", "星期五", "星期六", "星期日"],
        quotes: ["“", "”"],
        comma: "、",
        and: "和",
        or: "或",
    },
];

impl Language {
    fn listed(&self, parts: &[String], last: &str) -> String {
        match parts {
            [before @ .., end] if !before.is_empty() => format!("{}{last}{end}", before.join(self.comma)),
            _ => parts.concat(),
        }
    }
}

impl Form {
    /// Names of the days and times as the form has them.
    pub fn sentence(&self, language: &str) -> String {
        let language = LANGUAGES.iter().find(|of| of.name == language).unwrap_or(&LANGUAGES[0]);
        let on: Vec<String> = WEEKDAYS
            .iter()
            .zip(language.weekdays)
            .filter(|(day, _)| self.weekdays.iter().any(|of| of == *day))
            .map(|(_, name)| name.to_owned())
            .collect();
        let days =
            if on.len() == WEEKDAYS.len() { language.every_day.to_owned() } else { language.listed(&on, language.and) };
        let template = if self.what == Event::Topic { language.topic } else { language.message };
        let [open, close] = language.quotes;
        let words: Vec<String> = self.words.iter().map(|word| format!("{open}{word}{close}")).collect();
        // The words last, because they can have any text in them.
        template
            .replace("{days}", &days)
            .replace("{from}", &self.from.strftime("%H:%M").to_string())
            .replace("{to}", &self.to.strftime("%H:%M").to_string())
            .replace("{words}", &language.listed(&words, language.or))
    }
}
