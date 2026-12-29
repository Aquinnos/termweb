use std::str::FromStr;

use crate::sanitize::sanitize_inline;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Language {
    #[default]
    En,
    Pl,
}

impl Language {
    pub fn code(self) -> &'static str {
        match self {
            Language::En => "en",
            Language::Pl => "pl",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Language::En => "English",
            Language::Pl => "Polski",
        }
    }

    pub fn all() -> &'static [Language] {
        &[Language::En, Language::Pl]
    }
}

impl FromStr for Language {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "en" => Ok(Language::En),
            "pl" => Ok(Language::Pl),
            _ => Err(()),
        }
    }
}

pub fn is_confirm_yes(lang: Language, ch: char) -> bool {
    match lang {
        Language::En => matches!(ch, 'y' | 'Y'),
        Language::Pl => matches!(ch, 't' | 'T'),
    }
}

pub fn is_confirm_no(lang: Language, ch: char) -> bool {
    match lang {
        Language::En | Language::Pl => matches!(ch, 'n' | 'N'),
    }
}

/// Compile-time exhaustive table of static UI strings.
/// Adding a field without defining it in both `EN` and `PL` is a compile error.
pub struct Strings {
    // CLI
    pub cli_usage: &'static str,
    pub cli_error_prefix: &'static str,
    pub cli_missing_video: &'static str,
    pub cli_missing_images: &'static str,
    pub cli_unknown_option: &'static str,
    pub cli_too_many_args: &'static str,
    pub cli_http_init_error: &'static str,
    pub cli_cookie_save_error: &'static str,
    pub cli_terminal_error: &'static str,
    pub cli_help_body: &'static str,

    // UI headers & chrome
    pub suggestions_title: &'static str,
    pub suggestion_bookmark_tag: &'static str,
    pub suggestion_history_tag: &'static str,
    pub addr_title_normal: &'static str,
    pub addr_title_editing: &'static str,
    pub search_title: &'static str,
    pub field_password_label: &'static str,
    pub field_generic_label: &'static str,
    pub field_title_suffix: &'static str,
    pub content_loading_hint: &'static str,
    pub content_empty_hint: &'static str,
    pub badge_reader: &'static str,
    pub badge_img_on: &'static str,
    pub badge_img_off: &'static str,
    pub badge_mouse_off: &'static str,
    pub status_right: &'static str,
    pub new_tab_title: &'static str,

    // Layout labels
    pub empty_page_notice: &'static str,
    pub image_tag: &'static str,
    pub field_disabled_suffix: &'static str,
    pub default_submit: &'static str,
    pub default_button: &'static str,
    pub file_unsupported_display: &'static str,

    // App status & prompts
    pub status_ready: &'static str,
    pub status_images_on: &'static str,
    pub status_images_off: &'static str,
    pub status_images_disabled_by_flag: &'static str,
    pub status_images_unsupported: &'static str,
    pub status_js_on_post: &'static str,
    pub status_js_off_post: &'static str,
    pub status_js_on: &'static str,
    pub status_js_off: &'static str,
    pub status_yt_empty: &'static str,
    pub status_cannot_close_last_tab: &'static str,
    pub status_no_page_to_bookmark: &'static str,
    pub status_cannot_bookmark_page: &'static str,
    pub status_already_bookmarked: &'static str,
    pub status_select_bookmark_to_delete: &'static str,
    pub status_bookmark_not_found: &'static str,
    pub status_history_already_empty: &'static str,
    pub status_confirm_clear_history: &'static str,
    pub status_history_cleared: &'static str,
    pub status_clear_history_cancelled: &'static str,
    pub status_download_already_active: &'static str,
    pub status_unknown_size: &'static str,
    pub status_select_link_to_download: &'static str,
    pub status_cannot_download_element: &'static str,
    pub status_no_http_client: &'static str,
    pub status_no_active_download: &'static str,
    pub status_download_cancelled: &'static str,
    pub status_clicking_element: &'static str,
    pub status_no_active_js_page: &'static str,
    pub status_toggling_field: &'static str,
    pub status_selecting_option: &'static str,
    pub status_submitting_form: &'static str,
    pub status_clicking_button: &'static str,
    pub status_editing_password: &'static str,
    pub status_editing_field: &'static str,
    pub status_field_checked: &'static str,
    pub status_field_unchecked: &'static str,
    pub status_radio_selected: &'static str,
    pub status_button_needs_js: &'static str,
    pub status_file_upload_unsupported: &'static str,
    pub status_field_disabled: &'static str,
    pub status_empty_select: &'static str,
    pub status_help_hint: &'static str,
    pub status_settings_hint: &'static str,
    pub status_no_prev_history: &'static str,
    pub status_no_next_history: &'static str,
    pub status_reader_off: &'static str,
    pub status_reader_fallback: &'static str,
    pub status_reader_on: &'static str,
    pub status_mouse_on: &'static str,
    pub status_mouse_off: &'static str,
    pub status_search_start: &'static str,
    pub status_search_ended: &'static str,
    pub status_no_active_search: &'static str,
    pub status_edit_address_hint: &'static str,
    pub status_link_num_cleared: &'static str,
    pub status_no_links: &'static str,
    pub status_edit_address_cancelled: &'static str,
    pub status_edit_field_cancelled: &'static str,
    pub status_typing_password: &'static str,
    pub status_typing_field: &'static str,
    pub status_field_updated: &'static str,

    // Internal pages: Help, Bookmarks, History, YouTube, Settings
    pub help_title: &'static str,
    pub help_heading: &'static str,
    pub bookmarks_title: &'static str,
    pub bookmarks_empty: &'static str,
    pub bookmarks_hint: &'static str,
    pub history_title: &'static str,
    pub history_empty: &'static str,
    pub history_hint: &'static str,
    pub yt_no_results: &'static str,
    pub settings_title: &'static str,
    pub settings_heading: &'static str,
    pub settings_hint: &'static str,
    pub settings_label_language: &'static str,
    pub settings_label_search: &'static str,
    pub settings_label_images: &'static str,
    pub settings_label_mouse: &'static str,
    pub settings_label_js: &'static str,
    pub settings_label_video: &'static str,
    pub settings_auto: &'static str,
    pub settings_search_env_note: &'static str,
    pub settings_cli_override_note: &'static str,
    pub settings_corrupted_note: &'static str,
    pub settings_saved: &'static str,
    pub settings_images_restart_note: &'static str,

    // Storage / Settings / Cookie error prefixes
    pub err_prefix: &'static str,
    pub err_bookmarks_prefix: &'static str,
    pub err_history_prefix: &'static str,
    pub err_history_save_prefix: &'static str,
    pub err_cookies_prefix: &'static str,
    pub err_download_prefix: &'static str,
    pub err_play_prefix: &'static str,
    pub err_settings_prefix: &'static str,
}

const EN: Strings = Strings {
    cli_usage: "Usage: termweb [OPTIONS] [URL or search query]",
    cli_error_prefix: "Error",
    cli_missing_video: "Missing value for --video.",
    cli_missing_images: "Missing value for --images.",
    cli_unknown_option: "Unknown option",
    cli_too_many_args: "Too many arguments",
    cli_http_init_error: "HTTP client initialization error",
    cli_cookie_save_error: "Failed to save cookies",
    cli_terminal_error: "Terminal error",
    cli_help_body: "\
Usage: termweb [OPTIONS] [URL or search query]

Options:
  --video <drm|kitty|sixel|tct>              Video output mode for mpv
  --images <auto|on|off|kitty|iterm2|sixel>  Inline image rendering mode
  --js                                       Start with Firefox JS engine enabled
  -h, --help                                 Print this help message and exit
  -V, --version                              Print version and exit

Key shortcuts:
  g, /          Edit address, search query, or :yt <query> (Delete/Ctrl+U clears)
  Tab, 0-9      Select link/field or jump by number (Enter opens)
  j, k, arrows  Scroll page (Space/PgDn/PgUp/Home/G)
  h, l, Bksp    History back / forward
  B, H, S       Bookmarks / History / Settings
  f, n, N       Find on page / next / previous match
  t, x, [, ]    New tab / close tab / previous / next tab
  J, r, i, m    Toggle JS / reader mode / inline images / mouse capture
  ?             Show full in-app help
  q, Ctrl+C     Quit",

    suggestions_title: " Suggestions [Tab / Shift+Tab] ",
    suggestion_bookmark_tag: "[B]",
    suggestion_history_tag: "[H]",
    addr_title_normal: " Address [g or /: edit | Delete/Ctrl+U: clear] ",
    addr_title_editing: " Address / :yt [Tab | Delete/Ctrl+U: clear | Enter | Esc] ",
    search_title: " Find on page [Enter | Delete/Ctrl+U: clear | Esc] ",
    field_password_label: "Password",
    field_generic_label: "Field",
    field_title_suffix: " [Enter | Delete/Ctrl+U: clear | Esc] ",
    content_loading_hint: "Loading page...",
    content_empty_hint: "Press 'g'/'/' for URL, search or :yt. 'B' bookmarks, 'S' settings, '?' help.",
    badge_reader: " [READER]",
    badge_img_on: " [IMG]",
    badge_img_off: " [IMG OFF]",
    badge_mouse_off: " [MOUSE OFF]",
    status_right: " | ? help | q quit",
    new_tab_title: "New tab",

    empty_page_notice: "No displayable content found. The page may require JavaScript.",
    image_tag: "image",
    field_disabled_suffix: "(disabled)",
    default_submit: "Submit",
    default_button: "Button",
    file_unsupported_display: "[file (unsupported)]",

    status_ready: "Ready. Press 'g' or '/' for URL, search, or :yt <query>.",
    status_images_on: "Inline images: enabled ('i' disables).",
    status_images_off: "Inline images: disabled ('i' enables).",
    status_images_disabled_by_flag: "Inline images are disabled (--images off).",
    status_images_unsupported: "Terminal does not support graphics (use --images kitty|iterm2|sixel).",
    status_js_on_post: "Switched engine to Firefox (JS). POST result is not resent.",
    status_js_off_post: "Switched engine to static HTML. POST result is not resent.",
    status_js_on: "Switched engine to Firefox (JS).",
    status_js_off: "Switched engine to static HTML.",
    status_yt_empty: "Error: Enter a query after :yt (e.g. :yt rust)",
    status_cannot_close_last_tab: "Cannot close the last tab.",
    status_no_page_to_bookmark: "No open page to bookmark.",
    status_cannot_bookmark_page: "This page cannot be bookmarked.",
    status_already_bookmarked: "Page is already bookmarked.",
    status_select_bookmark_to_delete: "Select a bookmark (Tab or type number) and press 'd' to delete it.",
    status_bookmark_not_found: "Bookmark not found in file.",
    status_history_already_empty: "History is already empty.",
    status_confirm_clear_history: "Clear all history? [y/n]",
    status_history_cleared: "History cleared.",
    status_clear_history_cancelled: "History clear cancelled.",
    status_download_already_active: "Another download is already active (press 'X' to cancel).",
    status_unknown_size: "unknown size",
    status_select_link_to_download: "Select a link (Tab or type number) and press 'D' to download it.",
    status_cannot_download_element: "Cannot download this element.",
    status_no_http_client: "Download error: HTTP client unavailable.",
    status_no_active_download: "No active download.",
    status_download_cancelled: "Download cancelled.",
    status_clicking_element: "Clicking element...",
    status_no_active_js_page: "No active JS page — reload the page.",
    status_toggling_field: "Toggling field...",
    status_selecting_option: "Selecting option...",
    status_submitting_form: "Submitting form...",
    status_clicking_button: "Clicking button...",
    status_editing_password: "Editing password: Enter confirms, Delete/Ctrl+U clears, Esc cancels.",
    status_editing_field: "Editing field: Enter confirms, Delete/Ctrl+U clears, Esc cancels.",
    status_field_checked: "Checkbox checked.",
    status_field_unchecked: "Checkbox unchecked.",
    status_radio_selected: "Option selected.",
    status_button_needs_js: "Button requires JS mode (press 'J').",
    status_file_upload_unsupported: "File uploads in forms are not supported.",
    status_field_disabled: "This field is disabled.",
    status_empty_select: "No options available.",
    status_help_hint: "Help (press 'h' or Backspace to go back).",
    status_settings_hint: "Settings (Tab/Enter to change, 'h' or Backspace to go back).",
    status_no_prev_history: "No previous page in history.",
    status_no_next_history: "No next page in history.",
    status_reader_off: "Reader mode: disabled.",
    status_reader_fallback: "Reader mode: no isolated content found — showing full page.",
    status_reader_on: "Reader mode: enabled.",
    status_mouse_on: "Mouse capture: enabled ('m' disables).",
    status_mouse_off: "Mouse capture: disabled (text selection enabled, 'm' enables).",
    status_search_start: "Find on page: Enter searches, Delete/Ctrl+U clears, Esc ends.",
    status_search_ended: "Search ended.",
    status_no_active_search: "No active search (press 'f').",
    status_edit_address_hint: "Editing address: Tab completes, Delete/Ctrl+U clears, Enter opens, Esc cancels.",
    status_link_num_cleared: "Link number cleared.",
    status_no_links: "No links on this page.",
    status_edit_address_cancelled: "Address edit cancelled.",
    status_edit_field_cancelled: "Field edit cancelled.",
    status_typing_password: "Typing password...",
    status_typing_field: "Typing in field...",
    status_field_updated: "Field updated.",

    help_title: "Help",
    help_heading: "Help — keyboard shortcuts",
    bookmarks_title: "Bookmarks",
    bookmarks_empty: "No bookmarks. Press 'b' on any page to save it.",
    bookmarks_hint: "Enter opens a bookmark; 'd' on a selected link deletes it.",
    history_title: "History",
    history_empty: "No saved history.",
    history_hint: "Enter opens a page; 'c' clears history (requires confirmation).",
    yt_no_results: "No search results found.",
    settings_title: "Settings",
    settings_heading: "Settings",
    settings_hint: "Use Tab / 1-6 and Enter to change a setting. Changes are saved automatically.",
    settings_label_language: "Language",
    settings_label_search: "Search engine (URL with {})",
    settings_label_images: "Inline images",
    settings_label_mouse: "Mouse capture",
    settings_label_js: "Default JS mode (Firefox)",
    settings_label_video: "Video mode (mpv)",
    settings_auto: "auto",
    settings_search_env_note: "Note: TERMWEB_SEARCH is set in the environment and takes precedence over the saved search engine.",
    settings_cli_override_note: "Note: command-line flags override saved settings for the current session.",
    settings_corrupted_note: "Warning: the config file is corrupted and will not be overwritten. Fix or remove it manually to save changes.",
    settings_saved: "Settings saved.",
    settings_images_restart_note: "Image mode saved (restart termweb to apply graphics protocol).",

    err_prefix: "Error",
    err_bookmarks_prefix: "Bookmarks error",
    err_history_prefix: "History error",
    err_history_save_prefix: "Failed to save history",
    err_cookies_prefix: "Cookies error",
    err_download_prefix: "Download error",
    err_play_prefix: "Playback error",
    err_settings_prefix: "Settings error",
};

const PL: Strings = Strings {
    cli_usage: "Użycie: termweb [OPCJE] [adres lub zapytanie]",
    cli_error_prefix: "Błąd",
    cli_missing_video: "Brak wartości dla --video.",
    cli_missing_images: "Brak wartości dla --images.",
    cli_unknown_option: "Nieznana opcja",
    cli_too_many_args: "Za dużo argumentów",
    cli_http_init_error: "Błąd inicjalizacji klienta HTTP",
    cli_cookie_save_error: "Błąd zapisu cookies",
    cli_terminal_error: "Błąd terminala",
    cli_help_body: "\
Użycie: termweb [OPCJE] [adres lub zapytanie]

Opcje:
  --video <drm|kitty|sixel|tct>              Tryb wyjścia wideo dla mpv
  --images <auto|on|off|kitty|iterm2|sixel>  Tryb wyświetlania obrazków w treści
  --js                                       Uruchom z domyślnym silnikiem Firefox JS
  -h, --help                                 Pokaż tę pomoc i zakończ
  -V, --version                              Pokaż wersję i zakończ

Najważniejsze skróty klawiszowe:
  g, /          Edycja adresu, zapytania lub :yt <fraza> (Delete/Ctrl+U czyści)
  Tab, 0-9      Wybór linku/pola lub skok po numerze (Enter otwiera)
  j, k, strzałki Przewijanie strony (Spacja/PgDn/PgUp/Home/G)
  h, l, Bksp    Historia wstecz / naprzód
  B, H, S       Zakładki / Historia / Ustawienia
  f, n, N       Szukanie na stronie / następne / poprzednie trafienie
  t, x, [, ]    Nowa karta / zamknij kartę / poprzednia / następna karta
  J, r, i, m    Przełącz JS / tryb samej treści / obrazki / mysz
  ?             Pełna pomoc w programie
  q, Ctrl+C     Wyjście",

    suggestions_title: " Podpowiedzi [Tab / Shift+Tab] ",
    suggestion_bookmark_tag: "[Z]",
    suggestion_history_tag: "[H]",
    addr_title_normal: " Adres [g lub /: edytuj | Delete/Ctrl+U: wyczyść] ",
    addr_title_editing: " Adres / :yt [Tab | Delete/Ctrl+U: wyczyść | Enter | Esc] ",
    search_title: " Szukaj na stronie [Enter | Delete/Ctrl+U: wyczyść | Esc] ",
    field_password_label: "Hasło",
    field_generic_label: "Pole",
    field_title_suffix: " [Enter | Delete/Ctrl+U: wyczyść | Esc] ",
    content_loading_hint: "Ładowanie strony...",
    content_empty_hint: "Wciśnij 'g'/'/' (URL, szukaj, :yt). 'B' zakładki, 'S' ustawienia, '?' pomoc.",
    badge_reader: " [TREŚĆ]",
    badge_img_on: " [OBR]",
    badge_img_off: " [OBR OFF]",
    badge_mouse_off: " [MYSZ OFF]",
    status_right: " | ? pomoc | q wyjście",
    new_tab_title: "Nowa karta",

    empty_page_notice: "Nie znaleziono treści do wyświetlenia. Strona może wymagać JavaScriptu.",
    image_tag: "obraz",
    field_disabled_suffix: "(nieaktywne)",
    default_submit: "Wyślij",
    default_button: "Przycisk",
    file_unsupported_display: "[plik (nieobsługiwane)]",

    status_ready: "Gotowy. Wciśnij 'g' lub '/', aby wpisać adres, zapytanie lub :yt <fraza>.",
    status_images_on: "Obrazki w treści: włączone ('i' wyłącza).",
    status_images_off: "Obrazki w treści: wyłączone ('i' włącza).",
    status_images_disabled_by_flag: "Obrazki w treści są wyłączone (--images off).",
    status_images_unsupported: "Terminal nie obsługuje grafiki (użyj --images kitty|iterm2|sixel).",
    status_js_on_post: "Przełączono silnik na Firefox (JS). Wynik POST nie jest ponawiany.",
    status_js_off_post: "Przełączono silnik na statyczny HTML. Wynik POST nie jest ponawiany.",
    status_js_on: "Przełączono silnik na Firefox (JS).",
    status_js_off: "Przełączono silnik na statyczny HTML.",
    status_yt_empty: "Błąd: Podaj frazę po :yt (np. :yt rust)",
    status_cannot_close_last_tab: "Nie można zamknąć ostatniej karty.",
    status_no_page_to_bookmark: "Brak otwartej strony do dodania do zakładek.",
    status_cannot_bookmark_page: "Tej strony nie można dodać do zakładek.",
    status_already_bookmarked: "Strona jest już w zakładkach.",
    status_select_bookmark_to_delete: "Zaznacz zakładkę (Tab lub wpisz numer) i wciśnij 'd', aby ją usunąć.",
    status_bookmark_not_found: "Nie znaleziono tej zakładki w pliku.",
    status_history_already_empty: "Historia jest już pusta.",
    status_confirm_clear_history: "Wyczyścić całą historię? [t/n]",
    status_history_cleared: "Wyczyszczono historię.",
    status_clear_history_cancelled: "Anulowano czyszczenie historii.",
    status_download_already_active: "Trwa już inne pobieranie (wciśnij 'X', aby je anulować).",
    status_unknown_size: "nieznany rozmiar",
    status_select_link_to_download: "Zaznacz link (Tab lub wpisz numer) i wciśnij 'D', aby go pobrać.",
    status_cannot_download_element: "Nie można pobrać tego elementu.",
    status_no_http_client: "Błąd pobierania: brak klienta HTTP.",
    status_no_active_download: "Brak aktywnego pobierania.",
    status_download_cancelled: "Anulowano pobieranie.",
    status_clicking_element: "Klikanie elementu...",
    status_no_active_js_page: "Brak aktywnej strony JS — przeładuj stronę.",
    status_toggling_field: "Przełączanie pola...",
    status_selecting_option: "Wybieranie opcji...",
    status_submitting_form: "Wysyłanie formularza...",
    status_clicking_button: "Klikanie przycisku...",
    status_editing_password: "Edycja hasła: Enter zatwierdza, Delete/Ctrl+U czyści, Esc anuluje.",
    status_editing_field: "Edycja pola: Enter zatwierdza, Delete/Ctrl+U czyści, Esc anuluje.",
    status_field_checked: "Zaznaczono pole.",
    status_field_unchecked: "Odznaczono pole.",
    status_radio_selected: "Wybrano opcję.",
    status_button_needs_js: "Przycisk wymaga trybu JS (wciśnij 'J').",
    status_file_upload_unsupported: "Wysyłanie plików w formularzach nie jest obsługiwane.",
    status_field_disabled: "To pole jest nieaktywne.",
    status_empty_select: "Brak opcji do wyboru.",
    status_help_hint: "Pomoc (wciśnij 'h' lub Backspace, aby wrócić).",
    status_settings_hint: "Ustawienia (Tab/Enter zmienia, 'h' lub Backspace wraca).",
    status_no_prev_history: "Brak wcześniejszej strony w historii.",
    status_no_next_history: "Brak kolejnej strony w historii.",
    status_reader_off: "Tryb samej treści: wyłączony.",
    status_reader_fallback: "Tryb samej treści: brak wyodrębnionej treści — pokazano pełną stronę.",
    status_reader_on: "Tryb samej treści: włączony.",
    status_mouse_on: "Przechwytywanie myszy: włączone ('m' wyłącza).",
    status_mouse_off: "Przechwytywanie myszy: wyłączone (można zaznaczać tekst, 'm' włącza).",
    status_search_start: "Szukaj na stronie: Enter szuka, Delete/Ctrl+U czyści, Esc kończy.",
    status_search_ended: "Zakończono wyszukiwanie.",
    status_no_active_search: "Brak aktywnego wyszukiwania (wciśnij 'f').",
    status_edit_address_hint: "Edycja adresu: Tab uzupełnia, Delete/Ctrl+U czyści, Enter otwiera, Esc anuluje.",
    status_link_num_cleared: "Wyczyszczono numer linku.",
    status_no_links: "Brak linków na stronie.",
    status_edit_address_cancelled: "Anulowano edycję adresu.",
    status_edit_field_cancelled: "Anulowano edycję pola.",
    status_typing_password: "Wpisywanie hasła...",
    status_typing_field: "Wpisywanie w pole...",
    status_field_updated: "Zaktualizowano pole.",

    help_title: "Pomoc",
    help_heading: "Pomoc — skróty klawiszowe",
    bookmarks_title: "Zakładki",
    bookmarks_empty: "Brak zakładek. Wciśnij 'b' na dowolnej stronie, aby ją zapisać.",
    bookmarks_hint: "Enter otwiera zakładkę; 'd' na wybranym linku usuwa zakładkę.",
    history_title: "Historia",
    history_empty: "Brak zapisanej historii.",
    history_hint: "Enter otwiera stronę; 'c' czyści historię (wymaga potwierdzenia).",
    yt_no_results: "Brak wyników wyszukiwania.",
    settings_title: "Ustawienia",
    settings_heading: "Ustawienia",
    settings_hint: "Użyj Tab / 1-6 i Enter, aby zmienić ustawienie. Zmiany zapisują się automatycznie.",
    settings_label_language: "Język",
    settings_label_search: "Wyszukiwarka (szablon URL z {})",
    settings_label_images: "Obrazki w treści",
    settings_label_mouse: "Przechwytywanie myszy",
    settings_label_js: "Domyślny tryb JS (Firefox)",
    settings_label_video: "Tryb wideo (mpv)",
    settings_auto: "auto",
    settings_search_env_note: "Uwaga: zmienna środowiskowa TERMWEB_SEARCH jest ustawiona i ma pierwszeństwo nad zapisaną wyszukiwarką.",
    settings_cli_override_note: "Uwaga: flagi linii poleceń mają pierwszeństwo nad zapisanymi ustawieniami w tej sesji.",
    settings_corrupted_note: "Ostrzeżenie: plik konfiguracji jest uszkodzony i nie zostanie nadpisany. Napraw go lub usuń ręcznie, aby zapisywać zmiany.",
    settings_saved: "Zapisano ustawienia.",
    settings_images_restart_note: "Zapisano tryb obrazków (uruchom ponownie termweb, aby zastosować protokół grafiki).",

    err_prefix: "Błąd",
    err_bookmarks_prefix: "Błąd zakładek",
    err_history_prefix: "Błąd historii",
    err_history_save_prefix: "Błąd zapisu historii",
    err_cookies_prefix: "Błąd cookies",
    err_download_prefix: "Błąd pobierania",
    err_play_prefix: "Błąd odtwarzania",
    err_settings_prefix: "Błąd ustawień",
};

pub fn strings(lang: Language) -> &'static Strings {
    match lang {
        Language::En => &EN,
        Language::Pl => &PL,
    }
}

pub fn help_items(lang: Language) -> &'static [(&'static str, &'static str)] {
    match lang {
        Language::En => &[
            ("g /", "Edit address, search query, or :yt <query> (Tab completes from history and bookmarks)"),
            ("f / Ctrl+F", "Find text on page (n/N next/previous match, Esc ends)"),
            ("Delete / Ctrl+U", "Clear the entire field in address bar, form field editing, and page search"),
            ("r", "Toggle reader mode"),
            ("i", "Toggle inline images"),
            ("m", "Toggle mouse capture (for terminal text selection)"),
            ("Mouse", "Wheel scrolls; left click opens a link, image, field, or tab"),
            ("Tab / Shift+Tab", "Select next / previous link or form field"),
            ("0-9 + Enter", "Open link, image, or field by number"),
            ("Enter", "Open selected link or image, or edit/submit form field"),
            ("j / k / arrows", "Scroll down / up (Space/PgDn/PgUp/Home/End/G)"),
            ("h / l / Backspace", "Tab history back / forward"),
            ("H / c", "Persistent browsing history / clear history (with confirmation)"),
            ("D / X", "Download selected link (or image) / cancel active download"),
            ("t / x / [ / ]", "New tab / close tab / previous / next tab"),
            ("b / B / d", "Add bookmark / bookmarks list / delete selected bookmark"),
            ("J", "Toggle static HTML / Firefox JS engine"),
            ("S", "Open settings page"),
            ("?", "This help page"),
            ("q / Ctrl+C", "Quit"),
        ],
        Language::Pl => &[
            ("g /", "Edycja adresu, zapytania lub :yt <fraza> (Tab uzupełnia z historii i zakładek)"),
            ("f / Ctrl+F", "Szukanie tekstu na stronie (n/N kolejne/poprzednie, Esc kończy)"),
            ("Delete / Ctrl+U", "Wyczyść całe pole w pasku adresu, edycji pola formularza i szukaniu"),
            ("r", "Przełącz tryb samej treści"),
            ("i", "Włącz / wyłącz obrazki w treści strony"),
            ("m", "Włącz / wyłącz przechwytywanie myszy (zaznaczanie tekstu)"),
            ("Mysz", "Kółko przewija; kliknięcie otwiera link, obraz, pole lub kartę"),
            ("Tab / Shift+Tab", "Wybór kolejnego / poprzedniego linku lub pola"),
            ("0-9 + Enter", "Otwarcie linku, obrazu lub pola po numerze"),
            ("Enter", "Otwarcie wybranego linku, obrazu lub edycja/wysłanie pola"),
            ("j / k / strzałki", "Przewijanie w dół / w górę (Spacja/PgDn/PgUp/Home/End/G)"),
            ("h / l / Backspace", "Historia karty wstecz / naprzód"),
            ("H / c", "Trwała historia przeglądania / wyczyść historię (z potwierdzeniem)"),
            ("D / X", "Pobierz wybrany link (lub obraz) / anuluj trwające pobieranie"),
            ("t / x / [ / ]", "Nowa karta / zamknij kartę / poprzednia / następna karta"),
            ("b / B / d", "Dodaj zakładkę / lista zakładek / usuń zaznaczoną zakładkę"),
            ("J", "Przełącz silnik HTML / Firefox JS"),
            ("S", "Otwórz stronę ustawień"),
            ("?", "Ta strona pomocy"),
            ("q / Ctrl+C", "Wyjście z programu"),
        ],
    }
}

pub fn fmt_download_badge(lang: Language, downloaded: &str, total: Option<&str>) -> String {
    match (lang, total) {
        (Language::En, Some(t)) => format!(" [DL {downloaded}/{t} | X cancel]"),
        (Language::En, None) => format!(" [DL {downloaded} | X cancel]"),
        (Language::Pl, Some(t)) => format!(" [POB {downloaded}/{t} | X anuluj]"),
        (Language::Pl, None) => format!(" [POB {downloaded} | X anuluj]"),
    }
}

pub fn fmt_loading(lang: Language, url: &str) -> String {
    match lang {
        Language::En => format!("Loading: {url}"),
        Language::Pl => format!("Ładowanie: {url}"),
    }
}

pub fn fmt_yt_searching(lang: Language, query: &str) -> String {
    match lang {
        Language::En => format!("Searching YouTube: {query}"),
        Language::Pl => format!("Szukanie na YouTube: {query}"),
    }
}

pub fn fmt_new_tab(lang: Language, current: usize, total: usize) -> String {
    match lang {
        Language::En => format!("New tab ({current}/{total})"),
        Language::Pl => format!("Nowa karta ({current}/{total})"),
    }
}

pub fn fmt_closed_tab(lang: Language, current: usize, total: usize) -> String {
    match lang {
        Language::En => format!("Closed tab ({current}/{total})"),
        Language::Pl => format!("Zamknięto kartę ({current}/{total})"),
    }
}

pub fn fmt_switched_tab(lang: Language, current: usize, total: usize) -> String {
    match lang {
        Language::En => format!("Tab {current}/{total}"),
        Language::Pl => format!("Karta {current}/{total}"),
    }
}

pub fn fmt_bookmark_added(lang: Language, title: &str) -> String {
    match lang {
        Language::En => format!("Bookmarked: {title}"),
        Language::Pl => format!("Dodano do zakładek: {title}"),
    }
}

pub fn fmt_bookmarks_count(lang: Language, count: usize) -> String {
    match lang {
        Language::En => format!("Bookmarks ({count})"),
        Language::Pl => format!("Zakładki ({count})"),
    }
}

pub fn fmt_invalid_bookmark_num(lang: Language, raw: &str) -> String {
    match lang {
        Language::En => format!("Invalid bookmark number: {raw}"),
        Language::Pl => format!("Nieprawidłowy numer zakładki: {raw}"),
    }
}

pub fn fmt_bookmark_deleted(lang: Language, title: &str) -> String {
    match lang {
        Language::En => format!("Removed bookmark: {title}"),
        Language::Pl => format!("Usunięto zakładkę: {title}"),
    }
}

pub fn fmt_history_count(lang: Language, count: usize) -> String {
    match lang {
        Language::En => format!("History ({count})"),
        Language::Pl => format!("Historia ({count})"),
    }
}

pub fn fmt_confirm_download(lang: Language, name: &str, size: &str) -> String {
    match lang {
        Language::En => format!("Download \"{name}\" ({size})? [y/n]"),
        Language::Pl => format!("Pobrać „{name}” ({size})? [t/n]"),
    }
}

pub fn fmt_invalid_link_num(lang: Language, raw: &str) -> String {
    match lang {
        Language::En => format!("Invalid link number: {raw}"),
        Language::Pl => format!("Nieprawidłowy numer linku: {raw}"),
    }
}

pub fn fmt_probing_download(lang: Language, url: &str) -> String {
    match lang {
        Language::En => format!("Checking download: {url}"),
        Language::Pl => format!("Sprawdzanie pliku do pobrania: {url}"),
    }
}

pub fn fmt_downloading(lang: Language, name: &str) -> String {
    match lang {
        Language::En => format!("Downloading \"{name}\" (press 'X' to cancel)..."),
        Language::Pl => format!("Pobieranie „{name}” (wciśnij 'X', aby anulować)..."),
    }
}

pub fn fmt_cancelling_download(lang: Language, name: &str) -> String {
    match lang {
        Language::En => format!("Cancelling download: {name}..."),
        Language::Pl => format!("Anulowanie pobierania: {name}..."),
    }
}

pub fn fmt_downloaded(lang: Language, path: &str, size: &str) -> String {
    match lang {
        Language::En => format!("Downloaded: {path} ({size})"),
        Language::Pl => format!("Pobrano: {path} ({size})"),
    }
}

pub fn fmt_download_cancelled_name(lang: Language, name: &str) -> String {
    match lang {
        Language::En => format!("Download cancelled: {name}"),
        Language::Pl => format!("Anulowano pobieranie: {name}"),
    }
}

pub fn fmt_playing(lang: Language, url: &str) -> String {
    match lang {
        Language::En => format!("Playing: {url}"),
        Language::Pl => format!("Odtwarzanie: {url}"),
    }
}

pub fn fmt_play_finished(lang: Language, url: &str) -> String {
    match lang {
        Language::En => format!("Finished playback: {url}"),
        Language::Pl => format!("Zakończono odtwarzanie: {url}"),
    }
}

pub fn fmt_selected_option(lang: Language, label: &str) -> String {
    match lang {
        Language::En => format!("Selected: {label}"),
        Language::Pl => format!("Wybrano: {label}"),
    }
}

pub fn fmt_selecting_option_named(lang: Language, label: &str) -> String {
    match lang {
        Language::En => format!("Selecting: {label}..."),
        Language::Pl => format!("Wybieranie: {label}..."),
    }
}

pub fn fmt_submitting_form_url(lang: Language, url: &str) -> String {
    match lang {
        Language::En => format!("Submitting form: {url}"),
        Language::Pl => format!("Wysyłanie formularza: {url}"),
    }
}

pub fn fmt_reader_fallback_title(lang: Language, title: &str) -> String {
    match lang {
        Language::En => format!("Reader mode: no isolated content found — showing full page ({title})."),
        Language::Pl => format!("Tryb samej treści: brak wyodrębnionej treści — pokazano pełną stronę ({title})."),
    }
}

pub fn fmt_loaded(lang: Language, title: &str) -> String {
    match lang {
        Language::En => format!("Loaded: {title}"),
        Language::Pl => format!("Załadowano: {title}"),
    }
}

pub fn fmt_tab_loaded(lang: Language, tab_num: usize, title: &str) -> String {
    match lang {
        Language::En => format!("Tab {tab_num}: loaded {title}"),
        Language::Pl => format!("Karta {tab_num}: załadowano {title}"),
    }
}

pub fn fmt_updated(lang: Language, title: &str) -> String {
    match lang {
        Language::En => format!("Updated: {title}"),
        Language::Pl => format!("Zaktualizowano: {title}"),
    }
}

pub fn fmt_tab_updated(lang: Language, tab_num: usize, title: &str) -> String {
    match lang {
        Language::En => format!("Tab {tab_num}: updated {title}"),
        Language::Pl => format!("Karta {tab_num}: zaktualizowano {title}"),
    }
}

pub fn fmt_js_stale(lang: Language, reason: &str) -> String {
    let r = sanitize_inline(reason);
    match lang {
        Language::En => format!("Page changed ({r}) — view refreshed."),
        Language::Pl => format!("Strona zmieniła się ({r}) — odświeżono widok."),
    }
}

pub fn fmt_tab_js_stale(lang: Language, tab_num: usize, reason: &str) -> String {
    let r = sanitize_inline(reason);
    match lang {
        Language::En => format!("Tab {tab_num}: page changed ({r}) — view refreshed."),
        Language::Pl => format!("Karta {tab_num}: strona zmieniła się ({r}) — odświeżono widok."),
    }
}

pub fn fmt_tab_error(lang: Language, tab_num: usize, err: &str) -> String {
    match lang {
        Language::En => format!("Tab {tab_num} error: {err}"),
        Language::Pl => format!("Karta {tab_num} błąd: {err}"),
    }
}

pub fn fmt_history_entry(lang: Language, title: &str, from_post: bool) -> String {
    match (lang, from_post) {
        (Language::En, true) => format!("History (POST result, not resent): {title}"),
        (Language::En, false) => format!("History: {title}"),
        (Language::Pl, true) => format!("Historia (wynik POST, nie wysłano ponownie): {title}"),
        (Language::Pl, false) => format!("Historia: {title}"),
    }
}

pub fn fmt_search_no_matches(lang: Language, query: &str) -> String {
    match lang {
        Language::En => format!("No matches for: \"{query}\""),
        Language::Pl => format!("Brak trafień dla: „{query}”"),
    }
}

pub fn fmt_search_match(lang: Language, idx: usize, count: usize, query: &str) -> String {
    match lang {
        Language::En => format!("Match {idx}/{count}: \"{query}\" (n/N next/prev, Esc ends)"),
        Language::Pl => format!("Trafienie {idx}/{count}: „{query}” (n/N kolejne, Esc kończy)"),
    }
}

pub fn fmt_link_number_buf(lang: Language, buf: &str) -> String {
    match lang {
        Language::En => format!("Link number: {buf} (Enter opens, Esc cancels)"),
        Language::Pl => format!("Numer linku: {buf} (Enter otwiera, Esc anuluje)"),
    }
}

pub fn fmt_link_not_found(lang: Language, number: usize) -> String {
    match lang {
        Language::En => format!("No link with number {number}."),
        Language::Pl => format!("Brak linku o numerze {number}."),
    }
}

pub fn fmt_focus_link(lang: Language, number: usize, url: &str) -> String {
    match lang {
        Language::En => format!("Link [{number}]: {url}"),
        Language::Pl => format!("Link [{number}]: {url}"),
    }
}

pub fn fmt_focus_image(lang: Language, number: usize, url: &str) -> String {
    match lang {
        Language::En => format!("Image [{number}]: {url}"),
        Language::Pl => format!("Obraz [{number}]: {url}"),
    }
}

pub fn fmt_focus_field(lang: Language, number: usize, label: &str) -> String {
    match (lang, label.is_empty()) {
        (Language::En, true) => format!("Form field [{number}]"),
        (Language::En, false) => format!("Field [{number}]: {label}"),
        (Language::Pl, true) => format!("Pole formularza [{number}]"),
        (Language::Pl, false) => format!("Pole [{number}]: {label}"),
    }
}

pub fn fmt_focus_clickable(lang: Language, number: usize, label: &str) -> String {
    match (lang, label.is_empty()) {
        (Language::En, true) => format!("Clickable element [{number}]"),
        (Language::En, false) => format!("Element [{number}]: {label}"),
        (Language::Pl, true) => format!("Element klikalny [{number}]"),
        (Language::Pl, false) => format!("Element [{number}]: {label}"),
    }
}
