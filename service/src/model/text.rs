//! Every sentence the everyday surfaces show, in one table keyed for
//! translation.
//!
//! A sentence is a template with named placeholders (`{speaker}`, `{ms}`),
//! so a translation can put the name, the number or the time wherever its
//! grammar wants them. A sentence whose words depend on a number names that
//! number as its plural selector and gives one form per plural category of
//! the language (English has two, Russian four), so "1 time" and "3 times"
//! come from the translator, not from code.
//!
//! English is complete by construction: [`english`] is an exhaustive match,
//! so a key without English text does not compile. The tests render every
//! state on every surface and fail when a key is never used, when a
//! template and its arguments disagree, or when another language is
//! missing a key or changes a key's placeholders.

use std::collections::BTreeSet;

/// The language the words are written in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Lang {
    English,
    /// A language that exists only in the tests: other word order, four
    /// plural forms, a decimal comma. It proves the model leaves both to
    /// the table. Missing keys fall back to English.
    #[cfg(test)]
    Test,
}

impl Lang {
    /// Every language with a table. A new language is added here and in
    /// [`Lang::template`]; the tests then demand every key from it.
    pub const ALL: &'static [Lang] = &[Lang::English];

    /// The template for `key`, or `None` when this language lacks it (the
    /// caller then falls back to English; the tests fail).
    pub fn template(self, key: Key) -> Option<Template> {
        match self {
            Lang::English => Some(english(key)),
            #[cfg(test)]
            Lang::Test => test_language(key),
        }
    }

    /// The plural category a number falls into in this language.
    pub fn plural(self, n: Number) -> Plural {
        match self {
            // English: "1" is singular; "0", "2", "0.5" and "1.5" are not.
            Lang::English => {
                if n.scale == 0 && n.value == 1 {
                    Plural::One
                } else {
                    Plural::Other
                }
            }
            // Russian's rule.
            #[cfg(test)]
            Lang::Test => {
                let n = n.normalized();
                if n.scale > 0 {
                    return Plural::Other;
                }
                let (m10, m100) = (n.value % 10, n.value % 100);
                if m10 == 1 && m100 != 11 {
                    Plural::One
                } else if (2..=4).contains(&m10) && !(12..=14).contains(&m100) {
                    Plural::Few
                } else {
                    Plural::Many
                }
            }
        }
    }

    /// The plural categories this language's plural templates must give.
    pub fn plural_categories(self) -> &'static [Plural] {
        match self {
            Lang::English => &[Plural::One, Plural::Other],
            #[cfg(test)]
            Lang::Test => &[Plural::One, Plural::Few, Plural::Many, Plural::Other],
        }
    }

    fn decimal_separator(self) -> char {
        match self {
            Lang::English => '.',
            #[cfg(test)]
            Lang::Test => ',',
        }
    }

    /// A number as this language writes it ("0.15").
    pub fn number(self, n: Number) -> String {
        let n = n.normalized();
        if n.scale == 0 {
            return n.value.to_string();
        }
        let digits = n.value.unsigned_abs().to_string();
        let scale = n.scale as usize;
        let padded = format!("{digits:0>width$}", width = scale + 1);
        let (int, frac) = padded.split_at(padded.len() - scale);
        let sign = if n.value < 0 { "-" } else { "" };
        format!("{sign}{int}{}{frac}", self.decimal_separator())
    }

    /// A time of day as this language writes it ("21:14").
    pub fn time(self, t: LocalTime) -> String {
        match self {
            Lang::English => format!("{:02}:{:02}", t.hour, t.minute),
            #[cfg(test)]
            Lang::Test => format!("{}.{:02}", t.hour, t.minute),
        }
    }

    /// `text` as a whole sentence: a full stop is added unless it already
    /// ends in one, an ellipsis or a question mark.
    pub fn sentence(self, text: &str) -> String {
        if text.ends_with(['.', '…', '?', '!']) {
            text.to_string()
        } else {
            format!("{text}.")
        }
    }

    /// Several parts of a one-line status, joined ("Playing on Kitchen ·
    /// Sonos · volume 32").
    pub fn join_parts(self, parts: &[String]) -> String {
        parts.join(" · ")
    }

    /// Renders `key` with `args`.
    pub fn get(self, key: Key, args: &[(&str, Arg<'_>)]) -> String {
        render(self, key, args)
    }
}

/// A time of day on the PC's clock, as the engine read it. The model has
/// no clock of its own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LocalTime {
    pub hour: u8,
    pub minute: u8,
}

impl LocalTime {
    pub const fn new(hour: u8, minute: u8) -> Self {
        LocalTime { hour, minute }
    }
}

/// A decimal number: `value / 10^scale` (`Number { value: 15, scale: 2 }`
/// is 0.15). Kept exact so that "0.15" never prints as "0.15000001".
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Number {
    pub value: i64,
    pub scale: u8,
}

impl Number {
    pub const fn int(value: i64) -> Self {
        Number { value, scale: 0 }
    }

    /// The same number without trailing zeros after the point.
    pub fn normalized(self) -> Self {
        let mut n = self;
        while n.scale > 0 && n.value % 10 == 0 {
            n.value /= 10;
            n.scale -= 1;
        }
        n
    }
}

/// A plural category (CLDR's names).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Plural {
    One,
    Few,
    Many,
    Other,
}

/// One entry of a language's table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Template {
    Text(&'static str),
    /// Words that depend on the number in the placeholder `on`.
    Plural {
        on: &'static str,
        one: Option<&'static str>,
        few: Option<&'static str>,
        many: Option<&'static str>,
        other: &'static str,
    },
}

impl Template {
    fn form(&self, category: Plural) -> &'static str {
        match *self {
            Template::Text(t) => t,
            Template::Plural { one, few, many, other, .. } => match category {
                Plural::One => one.unwrap_or(other),
                Plural::Few => few.unwrap_or(other),
                Plural::Many => many.unwrap_or(other),
                Plural::Other => other,
            },
        }
    }

    /// Every form this template has, for checks.
    pub fn forms(&self) -> Vec<&'static str> {
        match *self {
            Template::Text(t) => vec![t],
            Template::Plural { one, few, many, other, .. } => {
                [one, few, many, Some(other)].into_iter().flatten().collect()
            }
        }
    }

    /// The placeholder names this template uses (all forms together, plus
    /// the plural selector).
    pub fn placeholders(&self) -> BTreeSet<&'static str> {
        let mut names: BTreeSet<&'static str> =
            self.forms().into_iter().flat_map(placeholders_in).collect();
        if let Template::Plural { on, .. } = *self {
            names.insert(on);
        }
        names
    }
}

/// The `{name}` placeholders in one template string.
pub fn placeholders_in(text: &'static str) -> Vec<&'static str> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find('{') {
        let after = &rest[start + 1..];
        match after.find('}') {
            Some(end) => {
                out.push(&after[..end]);
                rest = &after[end + 1..];
            }
            None => break,
        }
    }
    out
}

/// A value for a placeholder.
#[derive(Clone, Copy, Debug)]
pub enum Arg<'a> {
    Text(&'a str),
    Num(Number),
}

impl<'a> From<&'a str> for Arg<'a> {
    fn from(s: &'a str) -> Self {
        Arg::Text(s)
    }
}
impl<'a> From<&'a String> for Arg<'a> {
    fn from(s: &'a String) -> Self {
        Arg::Text(s.as_str())
    }
}
impl From<Number> for Arg<'_> {
    fn from(n: Number) -> Self {
        Arg::Num(n)
    }
}
macro_rules! int_arg {
    ($($t:ty),*) => {$(
        impl From<$t> for Arg<'_> {
            fn from(n: $t) -> Self {
                Arg::Num(Number::int(n as i64))
            }
        }
    )*};
}
int_arg!(u8, u16, u32, u64, usize, i32, i64);

/// `t!(lang, Key, name = value, …)`: the sentence `Key` with its
/// placeholders filled.
macro_rules! t {
    ($lang:expr, $key:ident $(, $name:ident = $value:expr)* $(,)?) => {
        $lang.get(
            $crate::model::text::Key::$key,
            &[$((stringify!($name), $crate::model::text::Arg::from($value))),*],
        )
    };
}
pub(crate) use t;

#[cfg(test)]
thread_local! {
    /// Keys rendered on this thread, for the check that no key is unused.
    pub(crate) static USED: std::cell::RefCell<BTreeSet<Key>> =
        const { std::cell::RefCell::new(BTreeSet::new()) };
}

fn render(lang: Lang, key: Key, args: &[(&str, Arg<'_>)]) -> String {
    #[cfg(test)]
    USED.with(|u| {
        u.borrow_mut().insert(key);
    });
    let template = lang.template(key).unwrap_or_else(|| english(key));
    let category = match template {
        Template::Text(_) => Plural::Other,
        Template::Plural { on, .. } => match args.iter().find(|(n, _)| *n == on) {
            Some((_, Arg::Num(n))) => lang.plural(*n),
            _ => {
                debug_assert!(false, "{key:?}: no number for its plural selector `{on}`");
                Plural::Other
            }
        },
    };
    let text = template.form(category);
    debug_assert!(
        args.iter().all(|(name, _)| template.placeholders().contains(name)),
        "{key:?}: an argument its template doesn't use"
    );
    let mut out = String::with_capacity(text.len() + 16);
    let mut rest = text;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let name = &after[..end];
        match args.iter().find(|(n, _)| *n == name) {
            Some((_, Arg::Text(s))) => out.push_str(s),
            Some((_, Arg::Num(n))) => out.push_str(&lang.number(*n)),
            None => debug_assert!(false, "{key:?}: no value for `{name}`"),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

macro_rules! keys {
    ($($name:ident,)*) => {
        /// The key of one sentence in the table.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum Key { $($name,)* }
        impl Key {
            /// Every key, in table order.
            pub const ALL: &'static [Key] = &[$(Key::$name,)*];
        }
    };
}

keys! {
    // The app's fixed words.
    AppName,
    ThisPc,
    MaName,
    CantHear,
    SpeakerMissing,
    Settings,
    Unmute,

    // First run.
    FirstPickTitle,
    FirstPickAppsTitle,
    FirstSwitchAppsTitle,
    FirstAppsTitle,
    ClickSpeakerApps,
    ChosenAppsOn,
    ChosenAppsNowOn,
    ChosenAppsMoveSoon,
    ChosenAppsWhenStarting,
    ChosenAppsMoved,
    FirstNoChimeApps,
    FirstHearApps,
    FirstUsePcForNow,
    FirstLaterSpeakers,
    FirstPickChime,
    ChimeOnSpeaker,
    FirstSwitchTitle,
    FirstNoChime,
    FirstHearTitle,
    FirstHearLine,
    FirstDidntHearLouder,
    FirstHeardElsewhere,
    FirstChimeWaiting,
    FirstChimeRequested,
    FirstChimeReached,
    FirstChimeUnknown,
    FirstChimeNotFetched,
    FirstUseAnywayLine,
    LookingForMore,
    FirstVolume,
    PlayAgain,
    UseAnyway,
    ChooseAnotherSpeaker,
    FirstPlayingTitle,
    FirstStays,
    FirstIcon,
    HeardIt,
    DidntHear,
    Done,

    // The Now card.
    PlayingTitle,
    ReadyLine,
    NotRespondingTitle,
    RefusedTitle,

    // The panel's top.

    // First run.
    Close,

    // Buttons.
    Cancel,
    TrySpeakerAgain,
    ChooseApps,
    OpenShort,
    Reset,

    // Rows.
    KindSonos,
    KindSonosPair,
    KindSonosGroup,
    KindHomePod,
    KindHomePodPair,
    KindAppleTv,
    KindAirPlay,
    KindSendspin,
    KindSpeaker,
    RowNotFoundShort,
    RowNotConnected,
    RowWithAddress,
    RowRepairFirst,
    RowPairWaiting,
    Searching,
    BusyTitle,
    BusyOtherPcTitle,

    // Delay.
    DelayLabel,
    FigureAbout,
    ChangeRemoved,
    ChangeAdded,
    RemoveMs,
    AddMs,
    RemoveBare,
    AddBare,
    MsUnit,
    Removing,
    Adding,
    SoundBehind,
    SoundBreakingUp,

    // The tray.

    // The phone remote and the command line.
    PlaceStatus,
    CliPartVolume,
    CliPartMuted,
    CliRemoved,
    CliAdded,
    CliRemovedToOwn,
    CliAddedToOwn,
    CliRemovedMost,
    CliAddedMost,
    CliCantRemove,
    CliCantAdd,
    CliNoLess,
    CliSetTo,
    CliSetToMost,
    CliBackToOwn,
    CliRemovingSuffix,
    CliAddingSuffix,
    CliReconnectingSuffix,
    RefuseNoDelay,
    RefuseMaDelay,
    RefuseSteady,
    RefuseUnknownPlace,
    RefuseOnlyFromWindow,
    PhoneConnecting,
    PhoneCantReachYet,
    ApiOff,
    ApiKeyNeeded,
    PhoneNoAnswer,
    PhoneActionFailed,
    PhoneWaiting,
    PhoneCantReach,
    PhoneLinkGone,
    PhoneGetLink,
    PhoneReload,
    PhoneTapSpeaker,
    PhoneTapSpeakerApps,
    PhoneOnPc,
    PhoneOnPcEither,
    PhoneActGone,

    // Windows' name for the Stream To Speaker output device.
    DeviceForPlace,
    DeviceNotRunning,

    // The window of the app's watcher: it couldn't keep the app running,
    // or the app couldn't start.
    WatchStoppedTitle,
    WatchStopped,
    WatchSoundOn,
    WatchSoundMayBeOnApp,
    WatchSoundMayBeOnAppChoose,
    WatchStartAgain,
    WatchStartAgainQuestion,
    WatchNotReady,
    WatchGraphics,
    WatchCouldntStart,
    WatchInstanceBusy,
    WatchReasonInDetails,
    WatchShowDetails,
    WatchHideDetails,
    WatchCopyDetails,
    WatchCopied,
    WatchLogFolder,
    WatchDetailsVersion,
    WatchDetailsBuild,
    WatchDetailsEnd,
    WatchDetailsAt,
    WatchDetailsStack,
    WatchDetailsExitCode,
    WatchDetailsNotStarted,

    // The confirmation of a delay shortcut.

    // Notifications.
    NotifyStoppedTitle,
    NotifyTakenTitle,

    // The notice line.
    NoticeUpdate,

    // The situation-based panel and the system tray views.
    ThisPcInSentence,
    VolumeNumber,
    VolumeMuted,
    PlaceVolume,
    MaLevelSpoken,
    VolumeLimitTip,
    VolumeLimitGroupTip,
    PlaceVolumeLimited,
    MutePlace,
    UnmutePlace,
    RetryNoNetwork,
    WaitForNetwork,
    RetryNotResponding,
    Connecting,
    PausedOnSpeaker,
    PausedOnPc,
    RowCantReadSound,
    NotPlayingYet,
    NotResponding,
    NoNetworkConnection,
    PlayingInJoinedRoom,
    PlayingExcept,
    AppPlaysOnPc,
    Why,
    PlayingMuted,
    PlayingAtZero,
    PlayingChosenApps,
    PlayingApps,
    PlayingTwoApps,
    OnlyChosenApps,
    Playing,
    NothingToPlayOn,
    OutputWontPlay,
    NothingPlaying,
    NoOutputConnected,
    SwitchToPc,
    SwitchToSpeaker,
    PlayPcSoundOnSpeaker,
    SwitchByWay,
    SpeakerGear,
    MaGear,
    MissingWhySpoken,
    MaWhySpoken,
    RowPlayingElse,
    MayBeInUse,
    SpokenConnecting,
    SpokenNotResponding,
    SpokenNotFound,
    SpokenNotConnected,
    SpokenPlayingElse,
    SpokenMayBeInUse,
    SpokenRepairFirst,
    SpokenPairWaiting,
    NoneFoundLine,
    NoSpeakersOnNetwork,
    ClickSpeaker,
    ConnectingFromPlace,
    ConnectingToSpeaker,
    CancelConnecting,
    EnterTheCode,
    EnterThePassword,
    SwitchToPcNow,
    MoveInSeconds,
    MoveWhenSoundStarts,
    LostWifi,
    LostNetwork,
    PcNotConnected,
    SpeakerNotFound,
    PlayingOtherPc,
    GroupedWith,
    StoppedPlayingPc,
    AvailableAgain,
    StaysUntilSwitch,
    AtTime,
    MovedToPc,
    MovedAfterVpn,
    MovedAfterConnection,
    DidntRespond,
    AsksForCode,
    NeedsCode,
    NeedsPassword,
    AsksForPassword,
    SwitchingBackStops,
    DeviceTookOver,
    MovedAfterGroup,
    YouRemoved,
    SoundStayedHere,
    PlayingAtStartup,
    OutputDisconnected,
    MovedToPcSpeakers,
    MovedToOutput,
    OutputConnected,
    FromSpeakerHeadphones,
    FromSpeakerOutput,
    QuietForThirty,
    MovedFromSpeaker,
    SoundStillOn,
    CodeDidntWork,
    PasswordDidntWork,
    CouldntStartPlaying,
    RefusedConnection,
    AppOutputMissing,
    RestoreOutputLine,
    RestoreInSettings,
    RepairOutput,
    OutputTurnedOff,
    TurnOnOutputLine,
    TurnOnFailedLine,
    RepairingOutput,
    StaysMeanwhile,
    RepairDidntWork,
    RestartForOutput,
    // Repair didn't run: the panel's short notes (its button opens the
    // download page; "Can't hear it?" has the full sentences).
    RepairFilesChanged,
    RepairNoRecord,
    RepairNeedsApproval,
    ApprovalNotGiven,
    OutputIsBack,
    CanSwitchAgain,
    WindowsDidntSwitchLine,
    OpenWindowsSound,
    MaNotStarted,
    MaNotConnected,
    MaNotConnectedLine,
    MaPlaceLine,
    MaStartPcSound,
    HowToStart,
    HowToConnect,
    SpeakerWasPaused,
    CantReadSound,
    PausedBySpeaker,
    MicInUse,
    HearCallLate,
    ChimeStopsIt,
    PlayTestChime,
    SwitchStopsSound,
    SpeakerMayBeInUse,
    MayBeInUseLine,
    ReaderWouldPlay,
    ReaderWouldPlayLine,
    AboutMs,
    Seconds,
    SpeakerIs,
    BehindPictureEnd,
    WaysToSpeaker,
    Directly,
    LessDelay,
    Steadier,
    BehindPicture,
    BehindSteadier,
    ApplyingNewDelay,
    FixedWayDelay,
    FixedSpeakerDelay,
    LowerDelayLimit,
    UpperDelayLimit,
    ChangeStopsSound,
    SoundIsOnPc,
    NowAlsoPlaying,
    GroupedInSonos,
    NoSpeakerChosenWelcome,
    NoSpeakerChosen,
    ChooseByClock,
    ChooseInList,
    UntilYouSwitch,
    WindowCantDraw,
    RestartApp,
    QuitAndPlayOnPc,
    Quit,
    WindowStrip,
    AppStillRunning,
    IconByClock,
    IconOnTaskbar,
    IconInOverflow,
    QuitTheApp,

    // The notice line.
    NoticeNotLooking,
    ChooseWhereToLook,
    NoticeUpdated,
    NoticeDonate,
    Donate,
    HideForAWeek,
    DismissDonation,
    NoticeSaveRetry,
    SetOpenSettingsFolder,
    NoticeSaveRefused,
    NoticeSaveDiskFull,
    NoticeSaveRestart,
    NoticeLoadReset,
    NoticeLoadAll,
    NoticeLoadBackup,
    NoticeLoadCopy,
    NoticeShowKeptFile,
    NoticeMoreSettings,
    NoticeSpeakerSetting,
    NoticeSpeakerDelay,
    NoticeSpeakerName,
    NoticeUnnamedSpeaker,
    PcOutputEntry,
    SwitchToPcOutput,
    ListeningMember,
    ListeningUnknown,
    ListeningAtAddress,
    ListeningPartAddress,
    ListeningAllowedThen,
    ListeningAnyLater,
    DisconnectedWhenStarting,
    AppsDisconnectedWhenStarting,
    MissedPopupAt,
    RowTipNotFound,
    RowTipPairWaiting,
    RowTipRepairFirst,
    PcRowWithOutput,
    ListeningAsked,
    ListeningScope,
    ListeningAllowed,
    ListeningAllowThis,
    ListeningUndo,
    ListeningMore,

    // Settings: the panel's views and the dialogs.
    SetNavAbout,
    DiscardUpdate,
    ListeningReported,
    SetChimeTip,
    SetChimeBusy,
    SetExactDelay,
    SetDelayValue,
    SetDefaultDelay,
    SetDelayKeysLink,
    SetInactiveDelay,
    SetTone,
    SetToneLine,
    SetMoreTone,
    SetResetTone,
    SetVolumeLimit,
    SetVolumeLimitLine,
    SetVolumeLimitGroupLine,
    SetGroupLedByTwo,
    SetGroupLedByMore,
    SetGroupVolumeTwo,
    SetGroupVolumeMore,
    SetSonosMoreRooms,
    SetOneAtATime,
    SetTitlesLine,
    SetNameSaved,
    SetResetSettings,
    SetConfirmForget,
    SetForgetPairingQuestion,
    SetForgetPairing,
    SetPairedWith,
    SetPasswordForgotten,
    SetForgetPassword,
    SetPasswordSaved,
    SetHiddenHelp,
    SetTechnicalDetails,
    SetResetQuestion,
    SetRemoveQuestion,
    SetRemovalToPc,
    SetKeysHelp,
    SetPhoneHelp,
    SetCallsHelp,
    SetSomeAppsRest,
    SetSomeAppsHelp,
    SetSomeAppsOpen,
    SetSomeAppsOpenNone,
    SetSomeAppsStillSet,
    SetSomeAppsSilent,
    SetSomeAppsSilentSignIn,
    QuitLeavingAppsSilent,
    SetQuietSwitch,
    SetNotesSwitch,
    SetNotesHelp,
    SetMaHelp,
    SetMaNotConnectedNow,
    SetMaSetupUnfinished,
    SetUpnpKind,
    SetKindStatus,
    SetListAnd,
    SetDate,
    SetJanuary,
    SetFebruary,
    SetMarch,
    SetApril,
    SetMay,
    SetJune,
    SetJuly,
    SetAugust,
    SetSeptember,
    SetOctober,
    SetNovember,
    SetDecember,
    SetToday,
    SetYesterday,
    SetLeft,
    SetDbPlus,
    SetDbMinus,
    SetDbZero,
    SetCancel,
    SetShow,
    SetHide,
    SetCopy,
    SetCopied,
    SetRemove,
    SetBackButton,
    SetTryAgain,
    SetConnect,
    SetCheckNow,
    SetEnglish,
    SetShowNamed,
    SetLookOn,
    SetAllNetworks,
    SetLookingPinned,
    SetNotLookingOff,
    SetLookingNowhere,
    SetNetworkPlain,
    SetInListNow,
    SetInListNone,
    SetSearchAgain,
    SetSendspinLine,
    SetReportProblem,
    SetBass,
    SetTreble,
    SetPasswordTitle,
    SetSongTitles,
    SetDetailModel,
    SetDetailAddress,
    SetDetailConnection,
    SetRemoveNamed,
    SetHideFromList,
    SetPlayCalls,
    SetStartAtSignIn,
    SetSignInFailed,
    SetShortcutsSwitch,
    SetShortcutRemove,
    SetShortcutAdd,
    SetChangeKeys,
    SetChangeShortcutSpoken,
    SetShortcutTaken,
    SetShortcutRejected,
    SetLanguage,
    SetLanguageWindows,
    SetMaOffForRun,
    SetMaOffer,
    SetMaOfferLine,
    SetMaFailed,
    SetMaAllowAgain,
    SetMaStep1,
    SetMaStep1Line,
    SetMaFound,
    SetMaNotConnected,
    SetMaPublicLine,
    SetMaStep2,
    SetMaStep2Line,
    SetMaPaired,
    SetMaUnpair,
    SetMaUnpairQuestion,
    SetMaServerAt,
    SetMaServerId,
    SetMaStep3,
    SetMaStep3Line,
    SetMaPickedWaiting,
    SetMaPickHere,
    SetMaPlayed,
    SetMaPlayedOn,
    SetMaAllDone,
    SetMaTokenLine,
    SetCopyToken,
    SetMaAppearsAs,
    SetMaRenameWhen,
    SetMaDelayLine,
    SetAnyDeviceLine,
    SetPhone,
    SetCopyLink,
    SetNewLink,
    SetApi,
    SetApiHow,
    SetCopyKey,
    SetNewKey,
    SetWriteReport,
    SetShowWelcome,
    SetCheckLead,
    SetCheckOutputWontPlay,
    SetCheckOutputWontPlayLine,
    SetCheckNothingToPlayOnLine,
    SetCheckOnPc,
    SetCheckNotOnSpeaker,
    SetCheckAppsNotOnSpeaker,
    SetCheckTargetLine,
    SetCheckSwitchToFollow,
    CantHearWhySpoken,
    SetMissingNotFound,
    SetMissingLastFound,
    SetMissingByAddress,
    SetMissingByAddressLine,
    SetMissingFoundAgain,
    SetCheckStartSomething,
    SetCheckStartSomethingNoChime,
    SetCheckStartSomethingApps,
    SetCheckStartAppNoChime,
    SetCheckWaitsForSound,
    SetCheckPlaying,
    SetCheckAppPlays,
    SetCheckWindows,
    SetCheckWindowsDidntSwitch,
    SetCheckAppElsewhere,
    SetCheckAppElsewhereRest,
    SetCheckRestartApp,
    SetCheckSetOutput,
    SetCheckInputLost,
    SetCheckInputLostLine,
    SetCheckMaNotStarted,
    SetCheckPaused,
    SetCheckPausedApp,
    SetCheckPausedAppLine,
    PlayOnSpeaker,
    SetCheckMaNotConnected,
    SetCheckConnected,
    SetCheckNotConnected,
    SetCheckConnecting,
    SetCheckTaking,
    SetCheckNotAsking,
    SetCheckRefused,
    SetCheckRefusedUnnamed,
    SetCheckRefusedLine,
    SetAskedAt,
    SetAskedYesterday,
    SetAskedOn,
    SetAllowedNamed,
    SetAllowedUnnamed,
    SetAllowedLine,
    SetStopAllowing,
    SetStopAllowingNamed,
    SetCheckCantTell,
    SetCheckCantTellLine,
    SetTrySteady,
    SetCheckVolume,
    SetCheckVolumeLevel,
    SetCheckMuted,
    SetCheckZero,
    SetSetTo,
    SetCheckAllGood,
    SetCheckCantHearRoom,
    SetCheckUntested,
    SetCheckAppleTv,
    SetCheckLive,
    SetCheckStops,
    SetDriverAgainLine,
    SetDriverAgainLineRefused,
    SetDriverAgain,
    SetDriverAgainAsking,
    SetDriverAgainRunning,
    SetDriverAgainDone,
    SetDriverAgainRestart,
    SetDriverAgainNotApproved,
    SetDriverAgainFailed,
    SetDriverAgainBusy,
    SetDriverAgainLog,
    SetDriverAgainTryAgain,
    SetupFilesChanged,
    SetupNoRecord,
    SetDriverAgainFiles,
    SetDriverAgainNotAccepted,
    SetDriverAgainTestSigning,
    SetDriverAgainDevice,
    SetDriverAgainNotStarted,
    SetDriverAgainNoOutput,
    SetDriverAgainOutputOff,
    SetCheckPublicLine,
    SetCheckPublicAirPlayLine,
    SetCheckPublicNearLine,
    SetCheckPublicAirPlayNearLine,
    SetCheckNotReached,
    SetCheckNotReachedLine,
    SetCheckFirewall,
    SetCheckFirewallLine,
    SetOpenWindowsSecurity,
    SetNetworkNamed,
    SetFindLooking,
    SetFindPrivate,
    SetFindSearchOff,
    SetFindVpn,
    SetFindVpnLine,
    SetLookOnlyOn,
    SetFindPublic,
    SetFindPublicLine,
    SetOpenNetworkSettings,
    SetFindAirPlayFailed,
    SetFindAirPlayFailedLine,
    SetFindSendspinFailed,
    SetFindKeepsTrying,
    SetFindFailed,
    SetLookEverywhere,
    SetFindSameNetworkLine,
    SetAppVersion,
    SetDevBuild,
    SetNotChecked,
    SetChecking,
    SetUpToDate,
    SetCheckedAt,
    SetInstallHow,
    SetSetupHow,
    SetDownloadBytes,
    SetCheckingSignature,
    SetStartingSetup,
    SetSetupUnknown,
    SetUpdateRateLimited,
    SetUpdateCantRead,
    SetUpdateCantDownload,
    SetUpdateNoThread,
    SetOtherPublisher,
    SetSetupStoppedEarly,
    SetNotSignedLine,
    SetUpdateHow,
    SetUpdateAvailable,
    SetUpdateFailed,
    SetDownloading,
    SetClosesForSetup,
    SetClosesForSetupPc,
    SetNotSigned,
    SetUpdateCantReach,
    SetUpdateOtherHost,
    SetUpdateBrokeOff,
    SetUpdateDiskFull,
    SetUpdateCantSave,
    SetUpdateWithdrawn,
    SetUpdateNoSetup,
    SetUpdateReplaced,
    SetUpdateDamaged,
    SetUpdateCouldntCheck,
    SetUpdateWrongVersion,
    SetSetupOpen,
    SetSetupDidntStart,
    SetSetupCancelled,
    SetSetupFailed,
    SetUpdateNow,
    SetOpenDownloadPage,
    SetWhatsNew,
    SetSkipVersion,
    SetInstall,
    SetCheckUpdatesNow,
    SetDailyCheck,
    SetDailyCheckLine,
    SetAdvanced,
    SetAdvancedCount,
    SetAdvancedIntro,
    SetAdvancedDifferences,
    SetAdvancedReset,
    SetAdvancedResetDone,
    SetChangedDefault,
    SetChangedDefaultOff,
    SetUntilQuit,
    SetCarriedTitle,
    SetCarriedAirPlay,
    SetCarriedHomePod,
    SetCarriedBuffered,
    SetCarriedSpeakers,
    SetCarriedNoneKnown,
    SetCarriedReset,
    SetApply,
    SetApplyLine,
    SetGradually,
    SetAtOnce,
    SetCatchUp,
    SetCatchUpLine,
    SetFrames,
    SetDrift,
    SetDriftLine,
    SetPpm,
    SetPacing,
    SetPacingLine,
    SetMs,
    SetThisRun,
    SetForceRealtime,
    SetForceRealtimeLine,
    SetMfi,
    SetMfiLine,
    SetAlac,
    SetAlacLine,
    SetPairWith,
    SetOnYourTv,
    SetOnThisPc,
    SetLookAtTv,
    SetAskingForCode,
    SetCheckingCode,
    SetNoAnswerPairing,
    SetTimeRanOut,
    SetNewCode,
    SetCodeWrong,
    SetTypeCode,
    SetCodeName,
    SetGoesInBy,
    SetGoesIn,
    SetPairOnce,
    SetPasswordFor,
    SetChangePasswordLine,
    SetAsksPassword,
    SetPasswordWrong,
    SetPasswordKept,
    SetPasswordOnce,
    SetIdentityChanged,
    SetSendspinForgot,
    SetSendspinWrong,
    SetSpeakerShowsCode,
    SetPasteToken,
    SetTokenName,
    SetNoCodeToken,
    SetUseCodeInstead,
    SetPair,
    SetMaPairTitle,
    SetMaPairAsked,
    SetInMa,
    SetCopyCode,
    SetWaitingForMa,
    SetWaitingForMaLeft,
    SetClosesItself,
    SetAddress,
    SetFindDetailsLink,
    SetConnectionHint,
    SetPortHint,
    SetDescriptionHint,
    SetAddressHint,
    SetAddressWhere,
    SetCheckingAddress,
    SetNothingAt,
    SetFoundNamed,
    SetFoundLine,
    SetAddNamed,
    SetWayRecommended,
    SetWayPlain,
    SetConnectsBy,
    SetPort,
    SetDescriptionAddress,
    SetAddButton,
    SetPreset,
    SetPresetFlat,
    SetPresetBassBoost,
    SetPresetBassCut,
    SetPresetTrebleBoost,
    SetPresetVoice,
    SetPresetLoudness,
    SetPresetSmallSpeaker,
    SetPresetCustom,
    SetHeadroom,
    SetPreamp,
    SetBandName,
    SetWhatHappened,
    SetReportIncludes,
    SetReportDiagnostics,
    SetReportDiagnosticsLine,
    SetReportSpeakers,
    SetReportVersions,
    SetReportLog,
    SetReportLogNeedsSpeakers,
    SetReportLogLine,
    SetPreview,
    SetNothingSent,
    SetCopyReport,
    SetSaveReport,
    SetReportLogUnread,
    SetIssueNotOpened,
    SetSaveReportTitle,
    SetReportFileName,
    SetOpenIssue,
    SetReportCopied,
    SetReportSaved,
    SetReportSaveFailed,
    SetIssueOpened,
    SetProbeNoThread,
    SetReportVersionLine,
    SetPairingEnded,
    SetSaveAndChime,
    SetSavePassword,
    SetSpeakerGone,
    SetEnterCode,
    SetEnterPassword,
    SetFewerBands,
    SetSpokenDbPlus,
    SetSpokenDbMinus,
    SetSpokenDbZero,
    SetSpokenLevel,
    SetNameInApp,
    SetTwinNames,
    SetTwinNameOnly,
    SetShowInList,
    SetGeneralGroup,
    SetSoundGroup,
    SetNetworkGroup,
    SetOnlySomeApps,
    SetShowPhoneCode,
    SetApiHelp,
    SetApiKeyLine,
    SetKeyNew,
    SetKeyUnchanged,
    SetPhoneLinkLine,
    SetLinkMovedInUse,
    SetLinkMovedInUseUnknown,
    SetLinkMovedKept,
    SetLinkMoved,
    SetKeyMoved,
    ApiAddress,
    SetLinkMoveUnsaved,
    SetKeyMoveUnsaved,
    SetApiNoKey,
    SetPhoneOffUnsaved,
    SetAnyoneListens,
    SetAllow,
    SetAllowNamed,
    SetShortcutLine,
    SetPressKeysFor,
    SetNeedsCtrlOrAlt,
    SetPressOtherKeysFor,
    SetShiftKeptForLargeStep,
    SetKeysAlreadyFor,
    SetHoldForLarge,
    KindsBluetooth,
    KindsCast,
    SetOtherKinds,
    SetMissingViaMa,
    SetMissingViaMaLink,
    SetMissingNotFoundLine,
    SetMissingNotResponding,
    SetShowsUpWhen,
    SetLookingOnShort,
    SetNetworkNamedShort,
    SetAddByItsAddress,
    SetAddedNamed,
    SetByHandLink,
    SetFoundTwoWaysNamed,
    SetLookSendspin,
    SetExperimentalCap,
    SetHiddenFromList,
    SetCantPlayHeading,
    SetCantPlayFixShort,
    SetPairWaiting,
    SetPairWaitingLine,
    SetCheckPcPlaying,
    SetCheckPcMuted,
    SetCheckPcZero,
    SetCheckPcRoom,
    SetCheckOnPcLineView,
    SetMaLeadExperimental,
    SetMaPausedBoth,
    SetMaStateOff,
    SetMaStateSettingUp,
    SetMaStateNotConnected,
    SetMaStateReady,
    SetMaElsewhere,
    SetMaElsewhereLine,
    SetMaAddress,
    SetMaOtherAddresses,
    SetMaNoAddress,
    SetMaPortInUse,
    SetMaPortClosing,
    SetMaPortUnavailable,
    SetMaPortOther,
    SetCopyAddress,
    SetShowToken,
    SetHideToken,
    SetLicences,
    SetShowCounters,
    SetHideCounters,
    SetSkippedVersion,
    ListeningAllSpeakers,
    ListeningNamed,
    ListeningRunScope,
    ListeningTempScope,
    ListeningTempAllowed,
    ListeningRunAllowed,
    ListeningUnsaved,
    ListeningOnlyUnsaved,
    ListeningRetry,
    ListeningUnconfirmed,
    ListeningOffLine,

}

const fn text(s: &'static str) -> Template {
    Template::Text(s)
}

const fn plural(on: &'static str, one: &'static str, other: &'static str) -> Template {
    Template::Plural { on, one: Some(one), few: None, many: None, other }
}

/// The English table.
pub fn english(key: Key) -> Template {
    use Key::*;
    match key {
        AppName => text("Stream To Speaker"),
        ThisPc => text("This PC"),
        MaName => text("Music Assistant"),
        CantHear => text("Can’t hear it?"),
        SpeakerMissing => text("Speaker missing?"),
        Settings => text("Settings"),
        Unmute => text("Unmute"),
        FirstPickAppsTitle => text("Where should selected apps play?"),
        FirstSwitchAppsTitle => text("Play selected apps on {speaker}?"),
        FirstAppsTitle => text("{speaker} is ready for selected apps"),
        ChosenAppsOn => text("Selected apps play on {place}."),
        ChosenAppsNowOn => text("Your selected apps now play on {place}."),
        ChosenAppsMoveSoon => text("The sound from your selected apps moves to this PC in a few seconds."),
        ChosenAppsWhenStarting => text("If {speaker} still can’t play when your selected apps make sound, they play on this PC."),
        ChosenAppsMoved => text("The sound from your selected apps moved to this PC{when}."),
        ClickSpeakerApps => text("Click a speaker to play your selected apps on it."),
        FirstNoChimeApps => text("{speaker} can’t play a test chime first. Switch to it, then play something in a selected app."),
        FirstHearApps => text("If you did, selected apps will play on {speaker}."),
        FirstPickTitle => text("Where should this PC’s sound play?"),
        FirstUsePcForNow => text("Use this PC for now"),
        FirstLaterSpeakers => text("New speakers appear here as they’re found."),
        FirstPickChime => text("Click a speaker to hear a short chime on it."),
        ChimeOnSpeaker => text("Play a chime on {speaker}"),
        FirstSwitchTitle => text("Play this PC’s sound on {speaker}?"),
        FirstNoChime => text("{speaker} can’t play a test chime first. Switch to it, then play something on this PC to check."),
        FirstHearTitle => text("Did you hear the chime on {speaker}?"),
        FirstDidntHearLouder => text("Turn up the volume and listen near {speaker} while you play the chime again."),
        FirstHeardElsewhere => text("If you heard the chime in another room, that speaker is called “{speaker}” in this app."),
        FirstChimeWaiting => text("Waiting for {speaker} to ask for the chime…"),
        FirstChimeRequested => text("This PC received a request for the chime on {speaker}."),
        FirstChimeReached => text("{speaker} connected back to this PC during the chime."),
        FirstChimeUnknown => text("This PC can’t tell whether the chime reached {speaker}."),
        FirstChimeNotFetched => text("This PC hasn’t received a request for the chime on {speaker}."),
        FirstUseAnywayLine => text("If you can’t hear {speaker} from here, you can check later with something playing."),
        FirstHearLine => text("If you did, this PC’s sound will play on {speaker}."),
        LookingForMore => text("Searching for more speakers…"),
        FirstVolume => text("{speaker} volume"),
        PlayAgain => text("Play it again"),
        UseAnyway => text("Use {speaker} anyway"),
        ChooseAnotherSpeaker => text("Choose another speaker"),
        FirstPlayingTitle => text("{speaker} now plays this PC’s sound"),
        FirstStays => text("If {speaker} can’t play the sound, it moves to this PC and the app tells you why."),
        FirstIcon => text("Click the icon or open Stream To Speaker from the Start menu to return to your speakers and volume."),
        HeardIt => text("I heard it"),
        DidntHear => text("I didn’t hear it"),
        Done => text("Done"),

        PlayingTitle => text("Playing on {speaker}"),
        ReadyLine => text("Nothing on this PC is playing right now."),
        NotRespondingTitle => text("{speaker} isn’t responding"),
        RefusedTitle => text("Windows didn’t switch its sound output to {speaker}"),

        Close => text("Close"),

        Cancel => text("Cancel"),
        TrySpeakerAgain => text("Try {speaker} again"),
        ChooseApps => text("Select apps in Windows…"),
        OpenShort => text("Open"),
        Reset => text("Reset"),
        KindSonos => text("Sonos"),
        KindSonosPair => text("Sonos stereo pair"),
        KindSonosGroup => text("Sonos group"),
        KindHomePod => text("HomePod"),
        KindHomePodPair => text("HomePod stereo pair"),
        KindAppleTv => text("Apple TV"),
        KindAirPlay => text("AirPlay"),
        KindSendspin => text("Sendspin speaker"),
        KindSpeaker => text("Speaker"),
        RowNotFoundShort => text("Not found"),
        RowNotConnected => text("Not connected"),
        RowWithAddress => text("{name} ({address})"),
        RowRepairFirst => text("App needs repair"),
        RowPairWaiting => text("{found} of {of} found · can’t play yet"),
        Searching => text("Searching for speakers…"),
        BusyTitle => text("{speaker} is playing something else right now."),
        BusyOtherPcTitle => text("{speaker} is playing {pc}’s sound right now."),
        DelayLabel => text("Delay"),
        FigureAbout => text("about {seconds} s"),
        ChangeRemoved => text("{ms} ms removed"),
        ChangeAdded => text("{ms} ms added"),
        RemoveMs => text("{ms} ms less delay"),
        AddMs => text("{ms} ms more delay"),
        RemoveBare => text("Less delay"),
        AddBare => text("More delay"),
        MsUnit => text("ms"),
        Removing => text("Removing… {ms} ms to go"),
        Adding => text("Adding… {ms} ms to go"),
        SoundBehind => text("Sound lags the video?"),
        SoundBreakingUp => text("Sound cutting out?"),
        PlaceStatus => text("{place}: {state}"),
        CliPartVolume => text("volume {level}"),
        CliPartMuted => text("muted"),
        CliRemoved => text("{speaker}: removed {ms} ms — {total} in all."),
        CliAdded => text("{speaker}: added {ms} ms — {total} in all."),
        CliRemovedToOwn => text("{speaker}: removed {ms} ms — back to its default delay."),
        CliAddedToOwn => text("{speaker}: added {ms} ms — back to its default delay."),
        CliRemovedMost => {
            text("{speaker}: removed {ms} ms — {total} in all, the most {speaker} allows.")
        }
        CliAddedMost => {
            text("{speaker}: added {ms} ms — {total} in all, the most {speaker} allows.")
        }
        CliCantRemove => {
            text("{speaker}: can’t remove more — {speaker} allows at most {max} ms removed.")
        }
        CliCantAdd => text("{speaker}: can’t add more — {speaker} allows at most {max} ms added."),
        CliNoLess => {
            text("{speaker}: can’t remove more — it already plays with as little delay as it can.")
        }
        CliSetTo => text("{speaker}: set to {total}."),
        CliSetToMost => text("{speaker}: set to {total}, the most {speaker} allows."),
        CliBackToOwn => text("{speaker}: back to its default delay."),
        CliRemovingSuffix => text("Removing…"),
        CliAddingSuffix => text("Adding…"),
        CliReconnectingSuffix => text("Applying it: the sound stops for a few seconds."),
        RefuseNoDelay => text("{status} — no speaker delay to change."),
        RefuseMaDelay => {
            text("{status} — Music Assistant sets the delay for each of its speakers.")
        }
        RefuseSteady => {
            text("{speaker}: its delay can’t be changed this way. Choose “{way}” on {speaker}’s page.")
        }
        RefuseUnknownPlace => text("No speaker called “{name}” is in the list."),
        RefuseOnlyFromWindow => text("To play on “{speaker}”, pick it in the Stream To Speaker window."),
        PhoneConnecting => text("Connecting to {pc}…"),
        PhoneCantReachYet => text("Can’t reach {pc}."),
        PhoneNoAnswer => text("{pc} didn’t answer."),
        PhoneActionFailed => text("That didn’t work. Try again."),
        PhoneWaiting => text("Waiting for {pc}…"),
        PhoneCantReach => text("Can’t reach {pc}. Last update {time}."),
        PhoneLinkGone => text("This link no longer works."),
        PhoneGetLink => text("In Settings on the PC, make sure “Control from your phone” is on. Choose “Copy link”, or scan the code. If the code is hidden, choose “Show the code and link”."),
        PhoneReload => text("Reload"),
        PhoneTapSpeaker => text("Tap a speaker to play this PC’s sound on it."),
        PhoneTapSpeakerApps => text("Tap a speaker to play your selected apps on it."),
        PhoneOnPc => text("On the PC, choose “{act}”."),
        PhoneOnPcEither => text("On the PC, choose “{one}” or “{other}”."),
        PhoneActGone => text("That is no longer offered."),
        DeviceForPlace => text("{place} (Stream To Speaker)"),
        DeviceNotRunning => text("Stream To Speaker (not running)"),
        WatchStoppedTitle => text("Stream To Speaker stopped"),
        WatchStopped => text("Stream To Speaker stopped because of an error."),
        WatchSoundOn => text("This PC’s sound is on {output}."),
        WatchSoundMayBeOnApp => text(
            "This PC’s sound may still be going to the Stream To Speaker output device. Start the app again, or choose another output device in Windows’ sound settings.",
        ),
        WatchSoundMayBeOnAppChoose => text(
            "This PC’s sound may still be going to the Stream To Speaker output device. Choose another output device in Windows’ sound settings.",
        ),
        WatchStartAgain => text("Start it again"),
        WatchStartAgainQuestion => text("Start Stream To Speaker again?"),
        WatchNotReady => text("It didn’t finish starting within {seconds} seconds."),
        WatchGraphics => text(
            "This PC’s graphics can’t draw the app’s windows. A graphics driver from the maker of the PC or of its graphics card usually fixes this; in a virtual machine, turn on 3D acceleration.",
        ),
        WatchInstanceBusy => text("Another copy of Stream To Speaker is running on this PC. Quit it before starting the app again."),
        WatchCouldntStart => text("Stream To Speaker couldn’t start."),
        WatchReasonInDetails => text("The details say what went wrong."),
        WatchShowDetails => text("Show details"),
        WatchHideDetails => text("Hide details"),
        WatchCopyDetails => text("Copy details"),
        WatchCopied => text("The details are copied."),
        WatchLogFolder => text("Open the log folder"),
        WatchDetailsVersion => text("Stream To Speaker {version}"),
        WatchDetailsBuild => text("Stream To Speaker {version}, built from commit {commit}"),
        WatchDetailsEnd => text("{time} · {what}"),
        WatchDetailsAt => text("{message} (at {place})"),
        WatchDetailsStack => text("Stack, as offsets into the program: {offsets}"),
        WatchDetailsExitCode => text("Exit code {code}"),
        WatchDetailsNotStarted => text("Couldn’t be started again: {why}"),

        NotifyStoppedTitle => text("{speaker} stopped responding"),
        NotifyTakenTitle => text("{speaker} is playing something else"),
        NoticeUpdate => text("Version {version} is ready to install."),
        ThisPcInSentence => text("this PC"),
        VolumeNumber => text("{level}"),
        VolumeMuted => text("Muted"),
        MaLevelSpoken => text("Level this PC sends to Music Assistant"),
        VolumeLimitTip => text("{speaker}’s volume limit is {limit}. You can change it in the speaker’s settings."),
        VolumeLimitGroupTip => text("{speaker}’s volume limit is {limit} for the group as a whole. One room can be louder. You can change the limit in the group’s settings."),
        PlaceVolumeLimited => text("{place} volume, limited to {limit}"),
        SetCheckOutputWontPlay => text("Windows can’t play on this PC’s {output}."),
        SetCheckOutputWontPlayLine => text("Another app may be using this output on its own, or the output may have stopped responding. Stream To Speaker keeps trying. You can choose another output under This PC, or pick a speaker."),
        SetCheckNothingToPlayOnLine => text("Connect speakers or headphones to this PC, or pick a speaker in the panel."),
        PlaceVolume => text("{place} volume"),
        MutePlace => text("Mute {place}"),
        UnmutePlace => text("Unmute {place}"),
        RetryNoNetwork => text("No network connection. Trying again…"),
        WaitForNetwork => text("Waiting for this PC’s network…"),
        RetryNotResponding => text("Not responding. Trying again…"),
        Connecting => text("Connecting…"),
        PausedOnSpeaker => text("Paused on the speaker"),
        PausedOnPc => text("{app} is paused on this PC"),
        RowCantReadSound => text("Can’t get this PC’s sound"),
        NotPlayingYet => text("Not playing yet"),
        NotResponding => text("Not responding"),
        NoNetworkConnection => text("No network connection"),
        PlayingInJoinedRoom => text("Playing · now also in {room}"),
        PlayingExcept => text("Playing, except {app}"),
        AppPlaysOnPc => text("{app} plays on this PC"),
        Why => text("Why?"),
        PlayingMuted => text("Playing, muted"),
        PlayingAtZero => text("Playing at volume 0"),
        PlayingChosenApps => text("Playing · only selected apps"),
        PlayingApps => text("Playing · {apps}"),
        PlayingTwoApps => text("Playing · {first} and {second}"),
        OnlyChosenApps => text("Selected apps are quiet"),
        Playing => text("Playing"),
        NothingToPlayOn => text("This PC has nothing to play on right now."),
        OutputWontPlay => text("This output isn’t playing. Still trying."),
        NothingPlaying => text("Nothing playing"),
        NoOutputConnected => text("No output connected"),
        SwitchToPc => text("Switch to this PC"),
        SwitchToSpeaker => text("Switch to {speaker}"),
        PlayPcSoundOnSpeaker => text("Play this PC’s sound on {speaker}"),
        SwitchByWay => text("Switch to {speaker} by {way}"),
        SpeakerGear => text("{speaker}’s settings: tone, delay, name"),
        MaGear => text("Music Assistant’s settings"),
        MissingWhySpoken => text("Why? Opens “Speaker missing?” for {speaker}"),
        MaWhySpoken => text("Why? Opens Music Assistant’s settings"),
        RowPlayingElse => text("Playing something else"),
        MayBeInUse => text("May be in use"),
        SpokenConnecting => text("{name}, connecting…"),
        SpokenNotResponding => text("{name}, not responding"),
        SpokenNotFound => text("{name}, not found"),
        SpokenNotConnected => text("{name}, not connected"),
        SpokenPlayingElse => text("{name}, playing something else"),
        SpokenMayBeInUse => text("{name}, may be in use"),
        SpokenRepairFirst => text("{name}, can’t play, app needs repair"),
        SpokenPairWaiting => text("{name}, {found} of {of} found, can’t play yet"),
        NoneFoundLine => text("Switch on your speaker and connect it to the same network as this PC. The app keeps searching."),
        NoSpeakersOnNetwork => text("No speakers found on the network."),
        ClickSpeaker => text("Click a speaker to play this PC’s sound on it."),
        ConnectingToSpeaker => text("Connecting to {speaker}…"),
        ConnectingFromPlace => text("Connecting to {speaker}. The sound stays on {place} and moves when {speaker} is ready."),
        CancelConnecting => text("Cancel connecting to {speaker}"),
        EnterTheCode => text("Enter the code…"),
        EnterThePassword => text("Enter the password…"),
        SwitchToPcNow => text("Switch to this PC now"),
        MoveInSeconds => text("The sound moves to this PC in a few seconds."),
        MoveWhenSoundStarts => text("If {speaker} still can’t play when sound starts, the sound plays on this PC."),
        LostWifi => text("This PC lost its Wi-Fi connection"),
        LostNetwork => text("This PC lost its network connection"),
        PcNotConnected => text("This PC isn’t connected to a network"),
        SpeakerNotFound => text("{speaker} can’t be found"),
        PlayingOtherPc => text("{speaker} is playing {pc}’s sound"),
        GroupedWith => text("{speaker} was grouped with {room}"),
        StoppedPlayingPc => text("{speaker} stopped playing this PC’s sound"),
        AvailableAgain => text("{speaker} is available again"),
        StaysUntilSwitch => text("The sound stays on this PC until you switch."),
        AtTime => text(" at {time}"),
        MovedToPc => text("The app moved the sound to this PC{when}."),
        MovedAfterVpn => text("The app moved the sound to this PC{when}, just after this PC connected to “{vpn}”."),
        MovedAfterConnection => text("The app moved the sound to this PC{when}, just after this PC made a new network connection."),
        DidntRespond => text("{speaker} didn’t respond"),
        AsksForCode => text("{speaker} asks for its code again"),
        NeedsCode => text("{speaker} needs its code"),
        NeedsPassword => text("{speaker} needs its password"),
        AsksForPassword => text("{speaker} asks for its password again"),
        SwitchingBackStops => text("Switching back stops what is playing there."),
        DeviceTookOver => text("Another device may have taken it over. Switching back stops what it plays."),
        MovedAfterGroup => text("The app moved the sound to this PC{when}. {speaker} can play it again once it leaves that group."),
        YouRemoved => text("You removed {speaker}"),
        SoundStayedHere => text("The sound stayed on this PC"),
        PlayingAtStartup => text("It was playing here when the app started."),
        OutputDisconnected => text("{name} disconnected"),
        MovedToPcSpeakers => text("The sound moved to this PC’s speakers{when}."),
        MovedToOutput => text("The sound moved to {output}{when}."),
        OutputConnected => text("{name} connected"),
        FromSpeakerHeadphones => text("The sound moved here from {speaker}. When they disconnect, it plays on this PC’s speakers."),
        FromSpeakerOutput => text("The sound moved here from {speaker}. When it disconnects, it plays on this PC’s speakers."),
        QuietForThirty => text("Nothing played for 30 minutes"),
        MovedFromSpeaker => text("The app moved the sound from {speaker} to this PC{when}."),
        SoundStillOn => text("The sound is still on {place}."),
        CodeDidntWork => text("That code didn’t work"),
        PasswordDidntWork => text("That password didn’t work"),
        CouldntStartPlaying => text("{speaker} couldn’t start playing"),
        RefusedConnection => text("{speaker} refused the connection"),
        AppOutputMissing => text("The Stream To Speaker output device is missing"),
        RestoreInSettings => text("Turn it back on in Windows’ sound settings, or reinstall the app."),
        RestoreOutputLine => text("The sound stays on this PC. Repair puts it back; it needs administrator approval."),
        RepairOutput => text("Repair"),
        OutputTurnedOff => text("The Stream To Speaker output device is turned off in Windows"),
        TurnOnOutputLine => text("Repair turns it back on."),
        TurnOnFailedLine => text("Windows didn’t turn it back on. Turn it on in Windows’ sound settings."),
        RepairingOutput => text("Repairing the Stream To Speaker output device…"),
        StaysMeanwhile => text("The sound stays on this PC meanwhile."),
        RepairDidntWork => text("Repair didn’t work: the Stream To Speaker output device is still missing"),
        RestartForOutput => text("Restarting the PC may help; if not, report the problem."),
        RepairNeedsApproval => text("Repair needs administrator approval, and it wasn’t given"),
        ApprovalNotGiven => text("The sound stays on this PC."),
        OutputIsBack => text("The Stream To Speaker output device is back"),
        CanSwitchAgain => text("You can switch to a speaker again."),
        WindowsDidntSwitchLine => text("Try again, or choose the Stream To Speaker output device in Windows’ sound settings."),
        OpenWindowsSound => text("Open Windows’ sound settings"),
        MaNotStarted => text("Music Assistant hasn’t started playing"),
        MaNotConnected => text("Music Assistant isn’t connected"),
        MaNotConnectedLine => text("This PC’s sound isn’t heard until it connects."),
        MaPlaceLine => text("Each speaker’s volume and delay are set in Music Assistant. The slider at the top sets the level this PC sends to it."),
        MaStartPcSound => text("In Music Assistant, play this PC’s line-in, or set Music Assistant to play it automatically."),
        HowToStart => text("How to start it"),
        HowToConnect => text("How to connect it"),
        SpeakerWasPaused => text("{speaker} is paused"),
        CantReadSound => text("Stream To Speaker can’t get this PC’s sound"),
        PausedBySpeaker => text("It was paused with its own buttons or app, so this PC’s sound isn’t heard there."),
        MicInUse => text("A microphone is in use"),
        HearCallLate => text("If this is a call, you will hear the other person late on {speaker}."),
        ChimeStopsIt => text("A test chime stops it, and it may not start again by itself."),
        PlayTestChime => text("Play a test chime"),
        SwitchStopsSound => text("Switching to {speaker} stops what it is playing."),
        SpeakerMayBeInUse => text("{speaker} may be in use"),
        MayBeInUseLine => text("The app can’t tell whether another device is playing on {speaker}. Switching to {speaker} stops anything playing on it."),
        ReaderWouldPlay => text("Your screen reader’s voice would play on {speaker} too"),
        ReaderWouldPlayLine => text("It would be late there. To keep it on this PC, choose this PC’s output in the screen reader’s own settings."),
        AboutMs => text("about {ms} ms"),
        Seconds => text("{seconds} s"),
        SpeakerIs => text("{speaker}’s delay is "),
        BehindPictureEnd => text("."),
        WaysToSpeaker => text("How this PC sends sound to {speaker}"),
        Directly => text("Directly"),
        LessDelay => text("Less delay"),
        Steadier => text("Steadier"),
        BehindPicture => text(" delay"),
        BehindSteadier => text(" delay, but cuts out less"),
        ApplyingNewDelay => text("Applying the new delay…"),
        FixedWayDelay => text("To change the delay, choose {way} above."),
        FixedSpeakerDelay => text("{speaker}’s delay can’t be changed."),
        LowerDelayLimit => text("{speaker} can’t play with less delay than this."),
        UpperDelayLimit => text("{speaker} can’t play with more delay than this."),
        ChangeStopsSound => text("Changing the delay stops {speaker}’s sound for a few seconds."),
        SoundIsOnPc => text("The sound is on this PC."),
        NowAlsoPlaying => text("Now also playing in {room}"),
        GroupedInSonos => text("{room} was grouped with {place} in the Sonos app."),
        NoSpeakerChosenWelcome => text("Your sound is on this PC. Choose a speaker here when you’re ready. Stream To Speaker switches the output device in Windows for you."),
        NoSpeakerChosen => text("No speaker chosen"),
        ChooseInList => text("The sound is still on {place}. Choose a speaker in the list."),
        ChooseByClock => text("The sound is still on {place}. Click the app’s icon in the system tray to choose a speaker."),
        UntilYouSwitch => text("{sentence} Until you switch, the sound stays on {place}."),
        WindowCantDraw => text("The app can’t draw its window right now."),
        RestartApp => text("Restart Stream To Speaker"),
        QuitAndPlayOnPc => text("Quit (sound returns to this PC)"),
        Quit => text("Quit"),
        WindowStrip => text("Closing this window keeps the sound playing. Click the app’s icon to open the controls."),
        AppStillRunning => text("The app is still running"),
        IconByClock => text("Look for the app’s icon in the system tray on the taskbar or under its ^ arrow (Show hidden icons)."),
        IconOnTaskbar => text("The app’s icon is in the system tray on the taskbar."),
        IconInOverflow => text("Open the ^ arrow (Show hidden icons) in the system tray on the taskbar to find the app’s icon."),
        QuitTheApp => text("Quit the app"),

        // The notice line.
        NoticeNotLooking => text("You chose to search only on {adapter}. It isn’t connected."),
        ChooseWhereToLook => text("Choose where to search"),
        NoticeUpdated => text("Updated to {version}."),
        NoticeDonate => text("Stream To Speaker is free. Donations pay for signing its sound driver."),
        Donate => text("Donate"),
        HideForAWeek => text("Remind me next week"),
        DismissDonation => text("Don’t ask me to donate again"),
        NoticeSaveDiskFull => text("The disk is full. Changes to settings will be lost when the app closes unless you free up space. The app keeps trying to save them."),
        NoticeSaveRefused => text("Windows won’t let the app save its settings. The file may be read-only or in use. Changes last only until the app closes. The app keeps trying."),
        SetOpenSettingsFolder => text("Open the settings folder"),
        NoticeSaveRetry => text("Changes to settings can’t be saved right now. They last until the app closes. The app keeps trying."),
        NoticeSaveRestart => text("The app couldn’t read all its settings. To protect the original file, changes last only until the app closes. Quit Stream To Speaker and start it again to retry."),
        NoticeLoadReset => text("Some settings couldn’t be read and were set back to their defaults: {settings}."),
        NoticeLoadAll => text("Your settings file couldn’t be read. The app started with default settings."),
        NoticeLoadBackup => text("Your settings file couldn’t be read. The app used its backup copy."),
        NoticeShowKeptFile => text("Show the file"),
        NoticeLoadCopy => text("A copy of the original settings is in the settings folder."),
        NoticeMoreSettings => text("and {count} more"),
        NoticeSpeakerSetting => text("{speaker}’s {setting}"),
        NoticeSpeakerDelay => text("delay"),
        NoticeSpeakerName => text("name"),
        NoticeUnnamedSpeaker => text("A speaker"),
        PcOutputEntry => text("This PC: {output}"),
        SwitchToPcOutput => text("Play on this PC using {output}"),
        ListeningMember => text("{speaker} lists {device} as part of its group. The device asked for this PC’s sound and didn’t get it."),
        ListeningReported => text("{speaker} lists this device as part of its group."),
        ListeningAtAddress => text("The device at {address}"),
        ListeningPartAddress => text("the speaker at {address}"),
        ListeningAllowedThen => text("If it stays silent, try {speaker} again. You can stop allowing it in {speaker}’s settings."),
        ListeningAnyLater => text("To stop allowing all devices, turn off “Let any device on this network get this PC’s sound” in Settings."),
        DisconnectedWhenStarting => text("Another device may be using {speaker}, so the next sound plays on this PC."),
        AppsDisconnectedWhenStarting => text("Another device may be using {speaker}, so your selected apps play on this PC when they make sound."),
        MissedPopupAt => text("Pop-up held at {time} · {message}"),
        RowTipNotFound => text("{speaker} hasn’t been found on this network. It can be picked when it’s found again."),
        RowTipPairWaiting => text("{speaker} needs both HomePods to play. This PC has found {found} of {of}."),
        RowTipRepairFirst => text("{speaker} can be picked once the Stream To Speaker output device is repaired."),
        DiscardUpdate => text("Discard download"),
        PcRowWithOutput => text("This PC, {output}"),
        ListeningAsked => text("{device} asked for this PC’s sound and didn’t get it."),
        ListeningScope => text("Once allowed, it gets the sound whenever {speaker} plays."),
        ListeningAllowed => text("{device} gets this PC’s sound whenever {speaker} plays."),
        ListeningAllowThis => text("Allow this device"),
        ListeningUndo => text("Undo"),
        ListeningMore => text("Show {count} more"),

        // Settings: the panel's views and the dialogs.
        SetNavAbout => text("About"),
        SetChimeTip => text("A short chime on {speaker} and nothing else. This PC’s sound stays where it is."),
        SetChimeBusy => text("{speaker} is playing something else. A test chime stops it, and it may not start again by itself."),
        SetDelayValue => text("Set"),
        SetDefaultDelay => text("Use the default: {ms} ms"),
        SetExactDelay => text("Type an exact delay…"),
        SetDelayKeysLink => text("Keyboard shortcuts for the delay…"),
        SetInactiveDelay => text("{speaker} isn’t playing now: you’ll hear a change the next time it plays."),
        SetTone => text("Tone"),
        SetToneLine => text("Changes only the sound this PC sends to {speaker}. {speaker}’s own settings stay as they are."),
        SetMoreTone => text("More tone controls…"),
        SetResetTone => text("Reset tone"),
        SetVolumeLimit => text("Volume limit"),
        SetVolumeLimitLine => text("The loudest this PC can make {speaker}. {speaker}’s own buttons and app aren’t limited."),
        SetVolumeLimitGroupLine => text("The loudest this PC can make the group as a whole: Sonos keeps the group’s volume as the average of its rooms, so one room can be louder. The rooms’ own buttons and the Sonos app aren’t limited."),
        SetGroupLedByTwo => text("These are {leader}’s settings. {other} plays along while the two are grouped."),
        SetGroupLedByMore => text("These are {leader}’s settings. {others} play along while they are grouped."),
        SetGroupVolumeTwo => text("The volume moves both."),
        SetGroupVolumeMore => text("The volume moves all of them."),
        SetSonosMoreRooms => text("To play in more rooms, group them in the Sonos app. The group shows here as one row."),
        SetOneAtATime => text("This PC’s sound plays on one speaker, or one Sonos group, at a time."),
        SetTitlesLine => text("Only from music apps such as Spotify or Apple Music. People who look at {speaker}’s display or its app can see them. Nothing from browsers or video players."),
        SetNameSaved => text("Saved"),
        SetPasswordSaved => text("This PC has a saved AirPlay password for {speaker}."),
        SetForgetPassword => text("Forget the password"),
        SetPasswordForgotten => text("Password forgotten. If {speaker} needs a password, it will ask again the next time you connect."),
        SetPairedWith => text("This PC has a saved pairing for {speaker}."),
        SetForgetPairing => text("Forget the pairing…"),
        SetForgetPairingQuestion => text("Forget this PC’s pairing with {speaker}? The next connection may need a new pairing code."),
        SetConfirmForget => text("Forget the pairing"),
        SetResetSettings => text("Reset these settings…"),
        SetHiddenHelp => text("Hidden speakers are listed in “Speaker missing?”, where they can be shown again."),
        SetTechnicalDetails => text("Technical details"),
        SetResetQuestion => text("Erases {speaker}’s pairing, password, volume limit, delay, tone and the choices on this page. {speaker} stays in the list while it is on your network; to take it off the list, hide it."),
        SetRemoveQuestion => text("This removes {speaker} and its settings from this PC. If it is found again, it is added as a new speaker."),
        SetRemovalToPc => text("The sound moves to this PC."),
        SetKeysHelp => text("They work in any app."),
        SetPhoneHelp => text("Your phone’s browser shows where the sound plays, switches between speakers, and sets the volume and the delay."),
        SetCallsHelp => text("This moves the output device Windows uses for calls. Even with this off, a browser or call app using the usual output device plays on the speaker when you select it."),
        SetSomeAppsOpen => text("Windows shows {apps} using the Stream To Speaker output device now."),
        SetSomeAppsOpenNone => text("Windows shows no apps using the Stream To Speaker output device right now."),
        SetSomeAppsStillSet => text("Windows keeps each app’s output device. Apps still set to the Stream To Speaker output device are silent when Stream To Speaker isn’t running. To undo this, choose Default for their output device in Windows."),
        SetSomeAppsRest => text("With this on, only selected apps play on the speaker. Everything else plays on this PC. The speaker stays quiet until a selected app plays."),
        SetSomeAppsHelp => text("Start the app you want to select and play something so Windows lists it. Set its output device in Windows to the one with “Stream To Speaker” in its name. Windows remembers your choice. Some apps need to restart before the change takes effect. To undo this, choose Default."),
        SetSomeAppsSilent => text("Selected apps are silent whenever Stream To Speaker isn’t running."),
        SetSomeAppsSilentSignIn => text("Selected apps are silent whenever Stream To Speaker isn’t running. If it doesn’t start when you sign in to Windows, open it to hear them again."),
        QuitLeavingAppsSilent => text("Quit, leaving selected apps silent"),
        SetQuietSwitch => text("Switch back to this PC after 30 minutes with nothing playing"),
        SetNotesSwitch => text("Show pop-ups about where the sound is playing"),
        SetNotesHelp => text("Pop-ups about a speaker that can’t play or an action you took can still appear. When Windows asks for quiet, the panel keeps the latest pop-up for you."),
        SetMaSetupUnfinished => text("Setup isn’t finished."),
        SetMaNotConnectedNow => text("Music Assistant isn’t connected right now."),
        SetMaHelp => text("For people who use Music Assistant."),
        SetUpnpKind => text("UPnP"),
        SetKindStatus => text("{kind} · {status}"),
        SetListAnd => text("{list} and {last}"),
        SetDate => text("{day} {month}"),
        SetJanuary => text("January"),
        SetFebruary => text("February"),
        SetMarch => text("March"),
        SetApril => text("April"),
        SetMay => text("May"),
        SetJune => text("June"),
        SetJuly => text("July"),
        SetAugust => text("August"),
        SetSeptember => text("September"),
        SetOctober => text("October"),
        SetNovember => text("November"),
        SetDecember => text("December"),
        SetToday => text("today {time}"),
        SetYesterday => text("yesterday {time}"),
        SetLeft => text("{time} left"),
        SetDbPlus => text("+{n} dB"),
        SetDbMinus => text("−{n} dB"),
        SetDbZero => text("0 dB"),
        SetCancel => text("Cancel"),
        SetShow => text("Show"),
        SetHide => text("Hide"),
        SetCopy => text("Copy"),
        SetCopied => text("Copied"),
        SetRemove => text("Remove"),
        SetBackButton => text("Back"),
        SetTryAgain => text("Show a new code"),
        SetConnect => text("Connect"),
        SetCheckNow => text("Check now"),
        SetEnglish => text("English"),
        SetShowNamed => text("Show {speaker}"),
        SetLookOn => text("Search for speakers on"),
        SetAllNetworks => text("All networks"),
        SetLookingPinned => text("Searching only from {address}, as set when the app was started."),
        SetNotLookingOff => text("You chose to search only on {adapter}. It isn’t connected. Speakers added by address still work."),
        SetLookingNowhere => text("Not searching: this PC isn’t connected to a network."),
        SetNetworkNamed => text("{adapter} “{network}” ({address})"),
        SetNetworkPlain => text("{adapter} ({address})"),
        SetInListNow => text("In the list now: {list}."),
        SetInListNone => text("No speakers in the list yet."),
        SetSearchAgain => text("Search again"),
        SetSendspinLine => text("ESPHome and other speakers that play from Music Assistant. This PC plays to them directly, without Music Assistant."),
        SetReportProblem => text("Report a problem"),
        SetBass => text("Bass"),
        SetTreble => text("Treble"),
        SetPasswordTitle => text("AirPlay password"),
        SetSongTitles => text("Show song titles on {speaker}"),
        SetDetailModel => text("Model: {value}"),
        SetDetailAddress => text("Address: {value}"),
        SetDetailConnection => text("Connection: {value}"),
        SetRemoveNamed => text("Remove {speaker}…"),
        SetHideFromList => text("Hide from the list"),
        SetPlayCalls => text("Use the speaker as the default communication device"),
        SetStartAtSignIn => text("Start when I sign in to Windows"),
        SetSignInFailed => text("Couldn’t change the start-at-sign-in setting: {why}"),
        SetShortcutsSwitch => text("Keyboard shortcuts for the delay"),
        SetShortcutRemove => text("{ms} ms less delay"),
        SetShortcutAdd => text("{ms} ms more delay"),
        SetChangeShortcutSpoken => text("Change the shortcut for {what}"),
        SetChangeKeys => text("Change…"),
        SetShortcutRejected => text("Windows didn’t accept this shortcut."),
        SetShortcutTaken => text("This shortcut is already in use. Choose another."),
        SetLanguage => text("Language"),
        SetLanguageWindows => text("Windows default ({language})"),
        SetMaOffForRun => text("Music Assistant is turned off for this run of Stream To Speaker (it was started with --no-sendspin)."),
        SetMaOffer => text("Let Music Assistant play this PC’s sound"),
        SetMaOfferLine => text("Makes this PC’s sound available in Music Assistant as a line-in."),
        SetMaFailed => text("Couldn’t start offering this PC to Music Assistant: {why}"),
        SetMaAllowAgain => text("Allow pairing again"),
        SetMaStep1 => text("Music Assistant finds this PC"),
        SetMaStep1Line => text("On the same network, Music Assistant lists this PC as “{pc}” under Players. Its built-in Sendspin Source plugin lets it play this PC’s sound once paired."),
        SetMaFound => text("Found by {server}. This PC appears there as “{pc}”."),
        SetMaNotConnected => text("Music Assistant isn’t connected to this PC right now. It connects by itself when it is running on the same network as this PC."),
        SetMaPublicLine => text("Windows treats “{network}” as a public network, and there Windows Firewall lets in only devices on this PC’s subnet: from another subnet, Music Assistant can’t reach this PC. If this is your home network or another one you trust, open its properties in Windows’ network settings and choose Private network."),
        SetMaStep2 => text("Pair"),
        SetMaStep2Line => text("In Music Assistant, open Settings → Players → “{pc}”. Press Start setup and choose Pair device. Type the 6-digit code shown on this PC."),
        SetMaPaired => text("Paired with {server}."),
        SetMaServerId => text("{server} (device ID {id})"),
        SetMaServerAt => text("{server} at {address}"),
        SetMaUnpairQuestion => text("Unpair {server}? It will stop getting this PC’s sound. To play it again, pair this PC again in Music Assistant."),
        SetMaUnpair => text("Unpair"),
        SetMaStep3 => text("Choose where it plays"),
        SetMaPickHere => text("Send this PC’s sound to Music Assistant"),
        SetMaPickedWaiting => text("Music Assistant is picked. Play something on this PC. To start it manually, select a speaker in Music Assistant, open Browse and play this PC’s line-in."),
        SetMaStep3Line => text("In the player settings for “{pc}” in Music Assistant, choose a speaker under “Automatically play line-in on”. Then pick Music Assistant in this app’s speaker list."),
        SetMaPlayed => text("Music Assistant has played this PC’s sound."),
        SetMaPlayedOn => text("Music Assistant played this PC’s sound on {date}."),
        SetMaAllDone => text("Music Assistant is in your speaker list. Pick it there to send this PC’s sound; it gets nothing otherwise."),
        SetMaTokenLine => text("Music Assistant pairs with a code. If another Sendspin server asks for a token, copy it here. A server with this token can pair without a code, so give it only to a server you run."),
        SetCopyToken => text("Copy token"),
        SetMaAppearsAs => text("Name in Music Assistant"),
        SetMaRenameWhen => text("Music Assistant gets this name the next time it connects."),
        SetMaDelayLine => text("There’s no delay setting here: Music Assistant sets the delay for each of its speakers."),
        SetAnyDeviceLine => text("Any device on this network can get this PC’s sound without asking."),
        SetPhone => text("Control from your phone"),
        SetCopyLink => text("Copy link"),
        SetNewLink => text("Make a new link"),
        SetApi => text("Let scripts and home automation control this app"),
        SetApiHow => text("How to use the API"),
        SetCopyKey => text("Copy key"),
        SetNewKey => text("Make a new key"),
        SetWriteReport => text("Report a problem"),
        SetShowWelcome => text("Show the welcome steps again"),
        SetCheckLead => text("Let’s find where the sound stops."),
        SetCheckNotOnSpeaker => text("You’re checking {speaker}. Your sound is on {place}."),
        SetCheckAppsNotOnSpeaker => text("You’re checking {speaker}. Your selected apps are set to play on {place}."),
        SetCheckTargetLine => text("Check that {speaker} is switched on and on the same network as this PC."),
        SetCheckSwitchToFollow => text("Switch to {speaker} to check its sound."),
        CantHearWhySpoken => text("Why? Opens “Can’t hear it?” for {speaker}"),
        SetMissingNotFound => text("This PC can’t find {speaker}."),
        SetMissingLastFound => text("Last found {when}. It appears again when this PC finds it on the network."),
        SetMissingByAddress => text("{speaker} was added by its address and isn’t responding at {address}."),
        SetMissingByAddressLine => text("Check that the speaker is on. If its address changed, add it below with its new address."),
        SetMissingFoundAgain => text("This PC found {speaker}."),
        SetCheckOnPc => text("Your sound is on this PC."),
        SetCheckStartSomething => text("Play something on this PC, or play a test chime on {speaker}."),
        SetCheckStartSomethingNoChime => text("Play something on this PC."),
        SetCheckStartSomethingApps => text("Play something in one of your selected apps, or play a test chime on {speaker}."),
        SetCheckStartAppNoChime => text("Play something in one of your selected apps."),
        SetCheckWaitsForSound => text("This check continues when something plays."),
        SetCheckPlaying => text("Something is playing on this PC."),
        SetCheckAppPlays => text("{app} is playing."),
        SetCheckWindows => text("Windows sends it to the Stream To Speaker output device."),
        SetCheckWindowsDidntSwitch => text("Windows didn’t switch its sound output to {speaker}."),
        SetCheckAppElsewhere => text("{app} is still playing on this PC’s {output}, not on {speaker}."),
        SetCheckAppElsewhereRest => text("{app} is still playing on this PC’s {output}. The rest goes to {speaker}."),
        SetCheckRestartApp => text("Set {app}’s output device in Windows to Default. If it still plays there, check its own sound settings. Some apps need a restart to switch outputs."),
        SetCheckSetOutput => text("Set {app}’s output device in Windows…"),
        SetCheckInputLost => text("Stream To Speaker can’t get this PC’s sound."),
        SetCheckInputLostLine => text("It keeps trying. {speaker} is silent meanwhile."),
        SetCheckMaNotStarted => text("Music Assistant hasn’t started playing."),
        SetCheckPaused => text("{speaker} is paused."),
        PlayOnSpeaker => text("Play on {speaker}"),
        SetCheckPausedApp => text("{speaker} paused {app}."),
        SetCheckPausedAppLine => text("To hear {app} again, press play in {app} on this PC."),
        SetCheckMaNotConnected => text("Music Assistant isn’t connected."),
        SetCheckConnected => text("Connected to {speaker}."),
        SetCheckNotConnected => text("Not connected."),
        SetCheckConnecting => text("Connecting to {speaker}…"),
        SetCheckTaking => text("{speaker} is getting the sound."),
        SetCheckNotAsking => text("{speaker} is connected but isn’t getting the sound."),
        SetCheckRefused => text("{device} ({address}) asked for the sound{when} and didn’t get it."),
        SetCheckRefusedUnnamed => text("A device at {address} asked for the sound{when} and didn’t get it."),
        SetCheckRefusedLine => text("Allow it only if you recognize it as part of {speaker}, such as its sub or a room grouped with it."),
        SetAskedAt => text(" at {time}"),
        SetAskedYesterday => text(" yesterday at {time}"),
        SetAskedOn => text(" on {date}"),
        SetAllowedNamed => text("{device} ({address}) is allowed: it gets this PC’s sound whenever {speaker} plays."),
        SetAllowedUnnamed => text("The device at {address} is allowed: it gets this PC’s sound whenever {speaker} plays."),
        SetAllowedLine => text("Some devices ask for the sound again by themselves within seconds. If it stays silent, try {speaker} again. You can stop allowing it here or in {speaker}’s settings."),
        SetStopAllowing => text("Stop allowing"),
        SetStopAllowingNamed => text("Stop allowing {who}"),
        SetCheckCantTell => text("This PC can’t tell whether {speaker} is playing."),
        SetCheckCantTellLine => text("HomePods and other AirPlay speakers accept the stream and report faults, but not whether they play."),
        SetTrySteady => text("Use “Steadier”"),
        SetCheckVolume => text("{speaker}’s volume."),
        SetCheckVolumeLevel => text("{level}, not muted."),
        SetCheckMuted => text("{speaker} is muted."),
        SetCheckZero => text("{speaker}’s volume is 0."),
        SetSetTo => text("Set to {level}"),
        SetCheckAllGood => text("Everything this PC can check looks right."),
        SetCheckCantHearRoom => text("This PC can’t check whether sound comes out of {speaker}. If it is still silent, the speaker itself may be the problem."),
        SetCheckUntested => text("This app hasn’t been tested on a real HomePod stereo pair. If {speaker} is silent, the app may be the cause. A report can help us find out why."),
        SetCheckAppleTv => text("Apple TVs that play through HomePods may not pass this PC’s sound on. Pick the HomePods instead."),
        SetCheckLive => text("This check updates by itself as things change."),
        SetCheckStops => text("It checks no further than the first broken step."),
        SetDriverAgainLine => text("If the sound still doesn’t reach the speaker, reinstalling the app’s sound driver may help. Windows asks for administrator approval first; then, for a moment, the speaker goes quiet and your sound may play on this PC instead."),
        SetDriverAgain => text("Reinstall the sound driver"),
        SetDriverAgainAsking => text("Windows is asking for administrator approval to reinstall the sound driver."),
        SetDriverAgainRunning => text("Reinstalling the sound driver… For a moment the speaker goes quiet, and your sound may play on this PC instead."),
        SetDriverAgainDone => text("The sound driver was reinstalled."),
        SetDriverAgainRestart => text("The sound driver was reinstalled. Windows must restart before it runs."),
        SetDriverAgainNotApproved => text("Reinstalling the sound driver needs administrator approval, and it wasn’t given."),
        SetDriverAgainFailed => text("Reinstalling the sound driver didn’t work."),
        SetDriverAgainBusy => text("The app is already repairing the Stream To Speaker output device. Try again when the repair has finished."),
        SetDriverAgainLineRefused => text("If Windows still won’t switch, reinstalling the sound driver may help. Windows asks for administrator approval, and sound may play briefly on this PC."),
        SetDriverAgainLog => text("The details are in {path}."),
        SetDriverAgainTryAgain => text("Restarting the PC and trying again may help."),
        SetupFilesChanged => text("Some of the app’s files have changed since Setup installed them. For safety, the app didn’t run them as administrator. Run Setup again to put them back."),
        SetupNoRecord => text("This copy of the app was installed without Setup or with an older Setup. Run the current Setup to be able to reinstall the sound driver here."),
        RepairFilesChanged => text("Some of the app’s files have changed since Setup installed them. Run Setup again."),
        RepairNoRecord => text("This copy was installed without Setup, or by an older one. Run the current Setup."),
        SetDriverAgainFiles => text("Some of the app’s files are missing from its folder, so nothing was run. Install the app again."),
        SetDriverAgainNotAccepted => text("Windows didn’t accept the driver, so this PC keeps the one it had."),
        SetDriverAgainTestSigning => text("This test build’s driver runs only in Windows’ test-signing mode."),
        SetDriverAgainDevice => text("Windows couldn’t set up the app’s sound device."),
        SetDriverAgainNotStarted => text("Windows didn’t start the driver."),
        SetDriverAgainNoOutput => text("Windows doesn’t show the Stream To Speaker output device."),
        SetDriverAgainOutputOff => text("The Stream To Speaker output device is turned off in Windows. Turn it on in Windows’ sound settings."),
        SetCheckPublicLine => text("{speaker} fetches the sound from this PC. On a public network, Windows Firewall lets in only devices on this PC’s subnet, and {speaker} is on another subnet. If this is your home network or another one you trust, open its properties in Windows’ network settings and choose Private network, then try {speaker} again."),
        SetCheckPublicAirPlayLine => text("On a public network, Windows Firewall lets in only devices on this PC’s subnet, and {speaker} is on another subnet. If this is your home network or another one you trust, open its properties in Windows’ network settings and choose Private network, then try {speaker} again."),
        SetCheckPublicNearLine => text("{speaker} fetches the sound from this PC. Public networks, such as a hotel’s, often keep their devices from reaching each other: then {speaker} can’t play this PC’s sound on this network. If this is your home network or another one you trust, open its properties in Windows’ network settings and choose Private network, then try {speaker} again."),
        SetCheckPublicAirPlayNearLine => text("Public networks, such as a hotel’s, often keep their devices from reaching each other: then {speaker} can’t connect back to this PC on this network. If this is your home network or another one you trust, open its properties in Windows’ network settings and choose Private network, then try {speaker} again."),
        SetCheckNotReached => text("{speaker} hasn’t connected back to this PC."),
        SetCheckNotReachedLine => text("An AirPlay speaker connects back to the PC it plays from, to keep in time with it, and usually plays nothing until it has."),
        SetCheckFirewall => text("A firewall on this PC may be stopping {speaker}."),
        SetCheckFirewallLine => text("For Windows’ own firewall: in Windows Security, open Firewall & network protection, choose Allow an app through firewall, and make sure Stream To Speaker is selected. Then try {speaker} again."),
        SetOpenWindowsSecurity => text("Open Windows Security"),
        SetFindLooking => text("Searching on {network}."),
        SetFindSearchOff => text("Not searching for speakers: speaker search was turned off when the app was started."),
        SetFindVpn => text("This PC is also connected to {network}."),
        SetFindVpnLine => text("That looks like a VPN, and a VPN can keep this PC from reaching speakers on your own network. If a speaker is missing, try again with the VPN off. Searching only on {adapter} leaves the VPN out."),
        SetLookOnlyOn => text("Search only on {adapter}"),
        SetFindPrivate => text("Windows treats “{network}” as a private network."),
        SetFindPublic => text("Windows treats “{network}” as a public network."),
        SetFindPublicLine => text("On a public network, Windows Firewall lets in only devices on this PC’s subnet: speakers on another subnet can’t reach this PC. If this is your home network or another one you trust, open its properties in Windows’ network settings and choose Private network."),
        SetOpenNetworkSettings => text("Open network settings"),
        SetFindAirPlayFailed => text("The search for AirPlay speakers couldn’t start."),
        SetFindAirPlayFailedLine => text("Stream To Speaker keeps trying. Meanwhile, you can add an AirPlay speaker by its address."),
        SetFindSendspinFailed => text("The search for Sendspin speakers couldn’t start."),
        SetFindKeepsTrying => text("Stream To Speaker keeps trying."),
        SetFindFailed => text("Searching failed on {adapter}."),
        SetLookEverywhere => text("Search all networks"),
        SetFindSameNetworkLine => text("Guest Wi-Fi usually keeps devices apart. A speaker on another network can be added by its address."),
        SetAppVersion => text("Stream To Speaker {version}"),
        SetDevBuild => text("Development build — update checks are off."),
        SetNotChecked => text("Not checked yet."),
        SetChecking => text("Checking for updates…"),
        SetUpToDate => text("You have the latest version."),
        SetCheckedAt => text("Checked {when}."),
        SetInstallHow => text("Install starts Setup, which closes Stream To Speaker during installation."),
        SetSetupHow => text("If Windows asks whether Setup may make changes, approve it. Setup then closes Stream To Speaker for a moment, installs the update and starts it again."),
        SetDownloadBytes => text("Downloading version {version}: {got} of {size} MB…"),
        SetCheckingSignature => text("Windows is checking the signature of Setup for version {version}…"),
        SetStartingSetup => text("Starting Setup for version {version}…"),
        SetSetupUnknown => text("Stream To Speaker couldn’t tell how Setup ended, and this copy wasn’t updated. Click Install to try again."),
        SetUpdateRateLimited => text("GitHub is answering too many requests from this network right now. Try again in an hour, or open the download page."),
        SetUpdateCantRead => text("Couldn’t read the newest release from GitHub. Try again later, or open the download page."),
        SetUpdateCantDownload => text("Couldn’t download Setup for version {version} from GitHub. Try again later, or get it from the download page."),
        SetUpdateNoThread => text("Stream To Speaker couldn’t go on with the update just now. Try again in a moment."),
        SetOtherPublisher => text("Setup for version {version} is signed, but with a different certificate than this copy of Stream To Speaker, so it can’t be installed from here. Get it from the download page instead."),
        SetSetupStoppedEarly => text("Setup stopped before installing anything (exit code {code}). Click Install to try again."),
        SetNotSignedLine => text("Stream To Speaker deleted the download. Check again later for a release that Windows accepts."),
        SetUpdateHow => text("Update now downloads Setup and has Windows check its signature. If that takes less than a minute and this app is in front, Setup starts. Otherwise, choose Install when you’re ready. Setup closes Stream To Speaker during installation."),
        SetUpdateAvailable => text("Version {version} is available."),
        SetUpdateFailed => text("Couldn’t check for updates."),
        SetDownloading => text("Downloading the update…"),
        SetClosesForSetup => text("{speaker} plays nothing from this PC while Setup installs the update."),
        SetClosesForSetupPc => text("Sound on this PC may stop briefly while Setup installs the update."),
        SetNotSigned => text("Windows doesn’t accept the signature on Setup for version {version}, so it wasn’t run."),
        SetUpdateCantReach => text("Couldn’t reach GitHub ({why}). Check that this PC is online, then try Update now again."),
        SetUpdateOtherHost => text("GitHub redirected the update to {address}, which Stream To Speaker doesn’t download from, so it stopped. Get Setup from the download page instead."),
        SetUpdateBrokeOff => text("The download stopped before it was complete. Click Update now to download it again."),
        SetUpdateDiskFull => text("There isn’t enough free space on drive {drive} for the update: it needs {mb} MB. Free some space, then click Update now."),
        SetUpdateCantSave => text("Couldn’t save the download on this PC ({why}). Click Update now to try again, or get Setup from the download page."),
        SetUpdateWithdrawn => text("Version {version} is no longer the newest release, so it wasn’t installed."),
        SetUpdateNoSetup => text("The release of version {version} has no Setup that Stream To Speaker can download. Get it from the download page instead."),
        SetUpdateReplaced => text("Setup for version {version} was replaced with another file after the app downloaded it, so the app didn’t run the one it had. Update now downloads the new one."),
        SetUpdateDamaged => text("What arrived isn’t the file GitHub lists for this version, so it was deleted. Click Update now to download it again."),
        SetUpdateCouldntCheck => text("Windows couldn’t finish checking the download’s signature ({why}), so it wasn’t run. Click Update now to try again."),
        SetUpdateWrongVersion => text("The download is signed by Stream To Speaker but isn’t Setup for version {version}, so it wasn’t run. Check again later for a corrected release."),
        SetSetupOpen => text("Setup for version {version} is running."),
        SetSetupDidntStart => text("Setup couldn’t be started ({why}). Click Install to try again."),
        SetSetupCancelled => text("Setup was cancelled, so nothing was installed."),
        SetSetupFailed => text("Setup ended without updating this copy of Stream To Speaker (exit code {code}). Click Install to try again, or get Setup from the download page."),
        SetUpdateNow => text("Update now"),
        SetOpenDownloadPage => text("Open the download page"),
        SetWhatsNew => text("What’s new"),
        SetSkipVersion => text("Skip this version"),
        SetInstall => text("Install"),
        SetCheckUpdatesNow => text("Check for updates now"),
        SetDailyCheck => text("Check for updates once a day"),
        SetDailyCheckLine => text("Sends only the app’s version to GitHub. Nothing is downloaded or installed by itself."),
        SetAdvanced => text("Advanced settings"),
        SetAdvancedCount => text("· {n} changed"),
        SetAdvancedIntro => text("For speakers that don’t play right with the usual settings. Most people never need these."),
        SetAdvancedDifferences => text("{n} of these differ from their defaults."),
        SetAdvancedReset => text("Reset them"),
        SetAdvancedResetDone => text("Reset."),
        SetChangedDefault => text("Changed. The default is {default}."),
        SetChangedDefaultOff => text("Changed. The default is off."),
        SetUntilQuit => text("Until Stream To Speaker quits"),
        SetCarriedTitle => text("Kept from an earlier version"),
        SetCarriedAirPlay => text("AirPlay delay: {ms} ms (the default is 2000 ms)."),
        SetCarriedHomePod => text("HomePod delay: {ms} ms (the default is 200 ms)."),
        SetCarriedBuffered => text("Single HomePods use the buffered stream."),
        SetCarriedSpeakers => text("These speakers still use them: {speakers}. Their delay changes if you use the defaults."),
        SetCarriedNoneKnown => text("AirPlay speakers whose delay you haven’t changed use them. None has been found yet."),
        SetCarriedReset => text("Use the defaults"),
        SetApply => text("Apply delay changes on Sonos and UPnP speakers"),
        SetApplyLine => text("Gradually has no gap. At once skips for a moment."),
        SetGradually => text("Gradually"),
        SetAtOnce => text("At once"),
        SetCatchUp => text("Catch-up step"),
        SetCatchUpLine => text("How much of a delay change is applied per packet on Sonos and UPnP speakers. Larger is faster but can click."),
        SetFrames => plural("count", "{count} frame", "{count} frames"),
        SetDrift => text("Clock drift correction"),
        SetDriftLine => text("For a speaker whose sound slowly runs ahead or falls behind: a fixed correction."),
        SetPpm => text("{ppm} ppm"),
        SetPacing => text("Silence pacing"),
        SetPacingLine => text("Milliseconds of real time per 10 ms of silence sent while nothing plays. Above 10 drains the speaker’s buffer."),
        SetMs => text("{ms} ms"),
        SetThisRun => text("These three go back to their defaults when the app quits."),
        SetForceRealtime => text("Never use AirPlay 2’s buffered stream"),
        SetForceRealtimeLine => text("Speakers on the 2-second delay then get the realtime stream, with the same delay. For AirPlay 2 speakers that stay silent on the buffered stream."),
        SetMfi => text("Try MFi encryption first"),
        SetMfiLine => text("For AirPlay receivers that refuse the usual encryption. A refused attempt can make a speaker unresponsive for up to half a minute."),
        SetAlac => text("Send AirPlay sound uncompressed"),
        SetAlacLine => text("For receivers that play compressed sound wrongly."),
        SetPairWith => text("Pair with {speaker}"),
        SetOnYourTv => text("On {speaker}"),
        SetOnThisPc => text("On this PC"),
        SetLookAtTv => text("Look at {speaker}: it’s showing a 4-digit code now. A wrong try makes it show a new one."),
        SetAskingForCode => text("Asking {speaker} to show a code…"),
        SetCheckingCode => text("Checking the code…"),
        SetNoAnswerPairing => text("Asking {speaker} to show a code didn’t work."),
        SetTimeRanOut => text("Time ran out."),
        SetNewCode => text("Show a new code"),
        SetCodeWrong => text("That code didn’t work. {speaker} is showing a new code."),
        SetTypeCode => text("Type the 4-digit code shown on {speaker}."),
        SetCodeName => text("Code"),
        SetGoesInBy => text("{left} · it’s sent when you type the fourth digit"),
        SetGoesIn => text("It’s sent when you type the fourth digit."),
        SetPairOnce => text("You do this once. The pairing is remembered."),
        SetPasswordFor => text("Password for {speaker}"),
        SetChangePasswordLine => text("Enter the AirPlay password from {speaker}’s settings."),
        SetAsksPassword => text("{speaker} asks for its AirPlay password."),
        SetPasswordWrong => text("That password didn’t work. You can check it in the speaker’s own settings."),
        SetPasswordKept => text("Saved on this PC for next time."),
        SetPasswordOnce => text("Used for this connection only: another speaker reports the same device ID, so it isn’t saved."),
        SetIdentityChanged => text("{speaker} reports a different device ID than the speaker this PC was paired with. Pair again only if it’s yours."),
        SetSendspinForgot => text("{speaker} forgot this PC’s pairing. Pair it again with its code."),
        SetSendspinWrong => text("That code didn’t work. Check it on the speaker and type it again."),
        SetSpeakerShowsCode => text("{speaker} is showing or saying a code. Type it here."),
        SetPasteToken => text("Paste {speaker}’s pairing token here. It starts with SP:"),
        SetTokenName => text("Pairing token"),
        SetNoCodeToken => text("No code? Paste its pairing token (starts with SP:)"),
        SetUseCodeInstead => text("Type a code instead"),
        SetPair => text("Pair"),
        SetMaPairAsked => text("{server} asked to pair with this PC. Type the code where it asks for it."),
        SetMaPairTitle => text("Pair this PC with Music Assistant"),
        SetInMa => text("In Music Assistant"),
        SetCopyCode => text("Copy code"),
        SetWaitingForMa => text("Waiting for Music Assistant…"),
        SetWaitingForMaLeft => text("Waiting for Music Assistant… {left}"),
        SetClosesItself => text("This window closes by itself when pairing finishes."),
        SetAddress => text("Address"),
        SetFindDetailsLink => text("Let the app find the details"),
        SetConnectionHint => text("Choose AirPlay for a HomePod, Apple TV or other AirPlay speaker. Choose UPnP for Sonos or another DLNA speaker."),
        SetPortHint => text("Leave this empty for the usual AirPlay port, 7000."),
        SetDescriptionHint => text("Enter the full URL of the speaker’s UPnP device description. You can find it in the maker’s documentation or a UPnP browser."),
        SetAddressHint => text("Speaker’s address"),
        SetAddressWhere => text("Find the speaker’s address in its own app or your router’s list of devices. For example, it might be 192.168.1.20 or kitchen.local."),
        SetCheckingAddress => text("Checking {address}…"),
        SetNothingAt => text("Nothing at {address} answered as a speaker. Check the address and that the speaker is on."),
        SetFoundNamed => text("Found {speaker}"),
        SetFoundLine => text("{kind} at {address} · {delay} delay"),
        SetAddNamed => text("Add {speaker}"),
        SetWayRecommended => text("{way} (recommended)"),
        SetWayPlain => text("{way}"),
        SetConnectsBy => text("Connection"),
        SetPort => text("Port"),
        SetDescriptionAddress => text("Device description URL"),
        SetAddButton => text("Add"),
        SetPreset => text("Preset"),
        SetPresetFlat => text("Flat"),
        SetPresetBassBoost => text("Bass boost"),
        SetPresetBassCut => text("Bass cut"),
        SetPresetTrebleBoost => text("Treble boost"),
        SetPresetVoice => text("Voice"),
        SetPresetLoudness => text("Loudness"),
        SetPresetSmallSpeaker => text("Small speaker"),
        SetPresetCustom => text("Custom"),
        SetHeadroom => text("Automatic headroom {db} keeps loud passages from distorting."),
        SetPreamp => text("Preamp"),
        SetBandName => text("{band} Hz"),
        SetWhatHappened => text("What happened?"),
        SetReportIncludes => text("The report includes"),
        SetReportDiagnostics => text("Playback diagnostics"),
        SetReportDiagnosticsLine => text("Playback statistics and the last error"),
        SetReportSpeakers => text("Speaker names, kinds, addresses and device IDs"),
        SetReportVersions => text("App version and operating system"),
        SetReportLog => text("The end of the log"),
        SetReportLogLine => text("Up to 400 recent lines from the app’s log. They may include speaker names and addresses."),
        SetReportLogNeedsSpeakers => text("Select “{option}” to include the log. It can contain those details too."),
        SetPreview => text("Preview"),
        SetNothingSent => text("The developers read reports on GitHub. Opening an issue copies the report and opens your browser. You need a free GitHub account to submit it. Paste the report and check it first. Anyone can read a submitted issue."),
        SetCopyReport => text("Copy report"),
        SetReportFileName => text("Stream To Speaker report {date} {time}.txt"),
        SetSaveReportTitle => text("Save the report"),
        SetIssueNotOpened => text("Report copied. The browser couldn’t open. To submit a public issue, open {address} and paste the report there."),
        SetReportLogUnread => text("The log couldn’t be read."),
        SetSaveReport => text("Save as a file…"),
        SetOpenIssue => text("Open a public GitHub issue"),
        SetReportCopied => text("Copied. Paste the report into a GitHub issue or a message to someone helping you."),
        SetReportSaveFailed => text("Couldn’t save the report there. Try another folder or copy the report."),
        SetReportSaved => text("Saved as “{file}”."),
        SetIssueOpened => text("Report copied. Paste it into the new GitHub issue and check it. Anyone can read it once you submit it."),
        SetProbeNoThread => text("Couldn’t start the search. Try again."),
        SetReportVersionLine => text("Stream To Speaker {version} · {os}"),
        SetPairingEnded => text("That pairing had already ended. Pick the speaker again to pair it."),
        SetSaveAndChime => text("Save and play the chime"),
        SetSavePassword => text("Save"),
        SetSpeakerGone => text("This speaker isn’t in the list any more."),
        SetEnterCode => text("Enter the code…"),
        SetEnterPassword => text("Enter the password…"),
        SetFewerBands => text("Fewer tone controls"),
        SetSpokenDbPlus => text("{what}, plus {n} decibels"),
        SetSpokenDbMinus => text("{what}, minus {n} decibels"),
        SetSpokenDbZero => text("{what}, 0 decibels"),
        SetSpokenLevel => text("{what} {level}"),
        SetTwinNameOnly => text("Another speaker is also named {name}. You can give this one its own name below."),
        SetTwinNames => text("Another speaker is also named {name}. Play a test chime to hear which one this is, then give it its own name below."),
        SetNameInApp => text("Name in this app"),
        SetShowInList => text("Show in the list"),
        SetOnlySomeApps => text("Send only selected apps to the speaker"),
        SetShowPhoneCode => text("Show the code and link"),
        SetApiHelp => text("Scripts on this network can use a key to switch speakers and change the volume and delay."),
        SetApiKeyLine => text("Anyone on this network with the key can control this app. Making a new key stops the old one working in every script."),
        SetKeyNew => text("Copy the new key into your scripts. The old key no longer works."),
        SetKeyUnchanged => text("The key couldn’t be replaced. Your scripts can still use the current key."),
        SetPhoneLinkLine => text("Anyone on this network with the link can move this PC’s sound to any listed speaker. Making a new link stops the old one working."),
        SetGeneralGroup => text("General"),
        SetSoundGroup => text("Sound"),
        SetNetworkGroup => text("Other devices on this network"),
        SetLinkMovedInUse => text("This link is new. Port {old}, which the old link named, is in use by {holder}, so this app now listens on port {new}, and the old link no longer works. Scan this code again, or copy this link to your phone."),
        SetLinkMovedInUseUnknown => text("This link is new. Port {old}, which the old link named, is in use by another program, so this app now listens on port {new}, and the old link no longer works. Scan this code again, or copy this link to your phone."),
        SetLinkMovedKept => text("This link is new. Windows keeps port {old}, which the old link named, for other uses now, so this app listens on port {new}, and the old link no longer works. Scan this code again, or copy this link to your phone."),
        SetLinkMoved => text("This link is new. This app now listens on port {new}, not on port {old}, which the old link named, so the old link no longer works. Scan this code again, or copy this link to your phone."),
        SetLinkMoveUnsaved => text("This link is new: the app listens on another port now, so the old link no longer works. But the new link couldn’t be saved: after a restart, the old link could work again. Save again before closing the app."),
        SetKeyMoveUnsaved => text("This key is new: the app listens on another port now, so the old key no longer works. But the new key couldn’t be saved: after a restart, the old key could work again. Save again before closing the app."),
        SetApiNoKey => text("Scripts can’t control this app now: the key saved for them can’t be read. Make a new key, then put it in your scripts."),
        SetPhoneOffUnsaved => text("Control from your phone is off now, but this change couldn’t be saved: after a restart, the phone link would work again. Save again before closing the app."),
        ApiOff => text("API access is off. In Settings, turn on Let scripts and home automation control this app."),
        ApiKeyNeeded => text("Send Authorization: Bearer followed by a space and the scripts key. In Settings, use Copy key under Let scripts and home automation control this app."),
        ApiAddress => text("API address: {address}"),
        SetKeyMoved => text("This key is new: this app now listens on port {new}, not on port {old}. Give your scripts the new port and the new key; the old key no longer works."),
        SetAnyoneListens => text("Let any device on this network get this PC’s sound"),
        SetAllow => text("Allow"),
        SetAllowNamed => text("Allow {who}"),
        SetShortcutLine => text("{what}: {keys}"),
        SetShiftKeptForLargeStep => text("Shift is reserved for the 100 ms step. Press other keys for {what}… (Esc to cancel)"),
        SetPressOtherKeysFor => text("Windows didn’t accept {keys}. Press other keys for {what}… (Esc to cancel)"),
        SetKeysAlreadyFor => text("{keys} is already the shortcut for {other}. Press other keys for {what}… (Esc to cancel)"),
        SetPressKeysFor => text("Press the new keys for {what}… (Esc to cancel)"),
        SetNeedsCtrlOrAlt => text("{keys} needs Ctrl or Alt. Press other keys for {what}… (Esc to cancel)"),
        SetHoldForLarge => text("Hold {key} with a shortcut to change the delay by {ms} ms."),
        SetShowsUpWhen => text("Speaker search finds Sonos, other UPnP speakers and AirPlay speakers such as HomePods and Apple TVs. Switch the speaker on and connect it to the same network as this PC."),
        SetLookingOnShort => text("Searching on {networks}"),
        KindsBluetooth => text("For a Bluetooth speaker, pair it with Windows and choose it under This PC."),
        KindsCast => text("Stream To Speaker can’t play to Chromecast or other Google Cast speakers."),
        SetOtherKinds => text("Have a different kind of speaker?"),
        SetMissingViaMa => text("Speakers that only Music Assistant can play to don’t appear here. Music Assistant can play this PC’s sound on them."),
        SetMissingViaMaLink => text("Set up Music Assistant"),
        SetMissingNotFoundLine => text("Check that the speaker is on and connected to the same network as this PC."),
        SetMissingNotResponding => text("{speaker} is on the network but isn’t responding."),
        SetNetworkNamedShort => text("{adapter} “{network}”"),
        SetAddByItsAddress => text("Add a speaker by its address"),
        SetAddedNamed => text("Added {speaker}."),
        SetByHandLink => text("Enter the details yourself…"),
        SetFoundTwoWaysNamed => text("{speaker} answered two ways. Which should this app use?"),
        SetLookSendspin => text("Search for Sendspin speakers"),
        SetExperimentalCap => text("Experimental."),
        SetHiddenFromList => text("Hidden from the list"),
        SetCantPlayHeading => text("Found, but this app can’t play to it"),
        SetCantPlayFixShort => text("Turn on AirPlay in the Apple TV’s settings."),
        SetPairWaiting => text("Only {found} of {speaker}’s {of} HomePods is found."),
        SetPairWaitingLine => text("{speaker} is a HomePod stereo pair: two HomePods that play as one. This PC can play to it only when both are found. Check that the other HomePod is plugged in and on the same network as this PC. If it is gone for good, ungroup the pair in the Home app: the HomePod that is here then plays on its own."),
        SetCheckPcPlaying => text("Windows is playing sound on {output}."),
        SetCheckPcMuted => text("This PC is muted."),
        SetCheckPcZero => text("This PC’s volume is 0."),
        SetCheckPcRoom => text("This PC can’t check what you hear. If {output} is silent, check its connection and volume."),
        SetCheckOnPcLineView => text("Pick a speaker in the panel; this check then follows the sound there."),
        SetMaLeadExperimental => text("Send this PC’s sound to Music Assistant, which can play it on any speaker it controls. Experimental."),
        SetMaPausedBoth => text("Pairing with a code is paused because wrong codes were entered too many times. If that wasn’t you, something on your network may be trying to pair."),
        SetMaStateOff => text("Off"),
        SetMaStateSettingUp => text("Being set up"),
        SetMaStateNotConnected => text("Not connected"),
        SetMaStateReady => text("Ready"),
        SetMaElsewhere => text("Music Assistant on another network?"),
        SetMaElsewhereLine => text("If Music Assistant runs on another network (another VLAN or subnet), it can’t find this PC by itself. In Music Assistant, open the Sendspin provider’s settings and add this PC’s address under “Manual IP addresses for discovery”. Music Assistant then connects to port {port} on this PC, and keeps trying until it gets through: a firewall between the networks has to let it."),
        SetMaAddress => text("This PC’s address: {address}"),
        SetMaOtherAddresses => text("If Music Assistant reaches this PC through another network adapter, use that one’s address instead: {addresses}."),
        SetMaNoAddress => text("This PC has no network address right now."),
        SetMaPortInUse => text("Port {wanted} is in use by another program, so this PC listens on port {port} instead. Music Assistant on the same network still finds it. For the address to work, close the program that uses port {wanted}, then turn “Let Music Assistant play this PC’s sound” off and on."),
        SetMaPortClosing => text("Port {wanted} wasn’t free yet when this was turned on again, so this PC listens on port {port} for now. Music Assistant on the same network still finds it. For the address to work, turn “Let Music Assistant play this PC’s sound” off and on again."),
        SetMaPortUnavailable => text("Port {wanted} can’t be used on this PC right now, so it listens on port {port}. Music Assistant on the same network still finds it, but the address works only once port {wanted} can be used. Details: {why}"),
        SetMaPortOther => text("This PC listens on port {port}, not on port {wanted}. Music Assistant on the same network still finds it, but the address works only on port {wanted}."),
        SetCopyAddress => text("Copy address"),
        SetHideToken => text("Hide the token"),
        SetShowToken => text("Show the token"),
        SetLicences => text("Licences and source"),
        SetShowCounters => text("Show live counters"),
        SetHideCounters => text("Hide live counters"),
        SetSkippedVersion => text("You skipped version {version}."),
        ListeningAllSpeakers => text("Allowing all devices applies to every speaker whenever the app runs, until you turn it off in Settings."),
        ListeningUnknown => text("Unknown device ({address})"),
        ListeningNamed => text("{name} ({address})"),
        ListeningRunScope => text("It asked while no speaker was playing. Allow it only if you recognize it. It can then get the sound while any speaker plays, until this app closes."),
        ListeningTempScope => text("Once allowed, it gets the sound when {speaker} plays, until this app closes."),
        ListeningTempAllowed => text("{device} gets this PC’s sound when {speaker} plays, until this app closes."),
        ListeningRunAllowed => text("{device} gets this PC’s sound while a speaker plays, until this app closes."),
        ListeningUnsaved => text("{device} is no longer allowed. Save this change again before closing the app or the device will be allowed again."),
        ListeningOnlyUnsaved => text("Only the speaker that plays gets this PC’s sound now, but this change couldn’t be saved: after a restart, any device on this network could get the sound again. Save again before closing the app."),
        ListeningRetry => text("Save again"),
        ListeningUnconfirmed => text("{device} can get the sound whenever {speaker} plays, once this app confirms it is the same device at this address."),
        ListeningOffLine => text("While this is off, only the speaker you picked and devices you allow get this PC’s sound. Turn it on and anyone on this network who knows the stream address can listen to everything this PC plays."),

    }
}

/// The test language's few sentences.
#[cfg(test)]
fn test_language(key: Key) -> Option<Template> {
    use Key::*;
    let four = |on, one, few, many, other| Template::Plural {
        on,
        one: Some(one),
        few: Some(few),
        many: Some(many),
        other,
    };
    Some(match key {
        DeviceNotRunning => text("Stream To Speaker (stopped)"),
        ChangeRemoved => text("removed: {ms}"),
        FigureAbout => text("≈{seconds} s"),
        SetFrames => four("count", "{count} (one)", "{count} (few)", "{count} (many)", "{count} (other)"),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_language_has_every_key_with_the_same_placeholders() {
        for &lang in Lang::ALL {
            for &key in Key::ALL {
                let t = lang.template(key).unwrap_or_else(|| panic!("{lang:?} lacks {key:?}"));
                assert_eq!(
                    t.placeholders(),
                    english(key).placeholders(),
                    "{lang:?} {key:?} uses other placeholders than English"
                );
                if let Template::Plural { one, few, many, .. } = t {
                    for cat in lang.plural_categories() {
                        let given = match cat {
                            Plural::One => one.is_some(),
                            Plural::Few => few.is_some(),
                            Plural::Many => many.is_some(),
                            Plural::Other => true,
                        };
                        assert!(given, "{lang:?} {key:?} lacks its {cat:?} form");
                    }
                }
            }
        }
    }

    #[test]
    fn every_template_is_well_formed() {
        for &key in Key::ALL {
            let t = english(key);
            for form in t.forms() {
                assert_eq!(
                    form.matches('{').count(),
                    form.matches('}').count(),
                    "{key:?}: unbalanced braces"
                );
                assert!(!form.contains('\''), "{key:?}: a straight apostrophe or quote");
                assert!(!form.contains('"'), "{key:?}: a straight quotation mark");
                assert!(!form.contains("..."), "{key:?}: three dots instead of an ellipsis");
            }
        }
    }

    #[test]
    fn numbers_and_times_as_english_writes_them() {
        let en = Lang::English;
        assert_eq!(en.number(Number { value: 15, scale: 2 }), "0.15");
        assert_eq!(en.number(Number { value: 20, scale: 2 }), "0.2");
        assert_eq!(en.number(Number { value: 200, scale: 2 }), "2");
        assert_eq!(en.number(Number { value: 174, scale: 2 }), "1.74");
        assert_eq!(en.number(Number { value: 5, scale: 2 }), "0.05");
        assert_eq!(en.number(Number::int(1000)), "1000");
        assert_eq!(en.time(LocalTime::new(9, 5)), "09:05");
        assert_eq!(en.time(LocalTime::new(21, 14)), "21:14");
        assert_eq!(en.plural(Number::int(1)), Plural::One);
        assert_eq!(en.plural(Number::int(3)), Plural::Other);
        assert_eq!(en.plural(Number { value: 15, scale: 2 }), Plural::Other);
    }

    #[test]
    fn plural_forms_follow_the_number() {
        let en = Lang::English;
        assert_eq!(t!(en, SetFrames, count = 1), "1 frame");
        assert_eq!(t!(en, SetFrames, count = 3), "3 frames");
        assert_eq!(t!(Lang::Test, SetFrames, count = 5), "5 (many)");
    }

    #[test]
    fn a_sentence_gets_one_full_stop() {
        let en = Lang::English;
        assert_eq!(en.sentence("Playing on Kitchen"), "Playing on Kitchen.");
        assert_eq!(en.sentence("Connecting to Kitchen…"), "Connecting to Kitchen…");
        assert_eq!(en.sentence("Done."), "Done.");
    }
}
