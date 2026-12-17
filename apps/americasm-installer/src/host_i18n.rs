//! The words of the launcher's Host page (make and run a server on this PC) in English,
//! Svenska, Português (BR), Español, Deutsch, Français and Polski: the same languages as the
//! server list filters and the server's control panel.
//!
//! The table is keyed by the English sentence; `{0}`, `{1}`... are filled in by [`trf`]. A
//! sentence that isn't in the table stays in English. The language follows Windows' display
//! language until the player picks one on the page; the pick is kept in
//! `%LOCALAPPDATA%\AmericasM\host-language.txt`.

use std::fmt::Display;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum HostLang {
    #[default]
    En,
    Sv,
    PtBr,
    Es,
    De,
    Fr,
    Pl,
}

/// Every language: the language, its tag, its own name and a short label for the switch.
pub const HOST_LANGS: [(HostLang, &str, &str, &str); 7] = [
    (HostLang::En, "en", "English", "EN"),
    (HostLang::Sv, "sv", "Svenska", "SV"),
    (HostLang::PtBr, "pt-BR", "Português (BR)", "PT"),
    (HostLang::Es, "es", "Español", "ES"),
    (HostLang::De, "de", "Deutsch", "DE"),
    (HostLang::Fr, "fr", "Français", "FR"),
    (HostLang::Pl, "pl", "Polski", "PL"),
];

impl HostLang {
    /// The BCP 47 tag (`pt-BR`), also passed to the control panel link as `?lang=`.
    pub fn tag(self) -> &'static str {
        HOST_LANGS
            .iter()
            .find(|(l, ..)| *l == self)
            .map_or("en", |(_, tag, ..)| tag)
    }

    /// Its own name (`Svenska`).
    pub fn name(self) -> &'static str {
        HOST_LANGS
            .iter()
            .find(|(l, ..)| *l == self)
            .map_or("English", |(_, _, name, _)| name)
    }

    /// A language tag (`sv-SE`, `pt`, `de_AT`) by its primary language; `None` for others.
    pub fn from_tag(tag: &str) -> Option<Self> {
        let primary = tag
            .trim()
            .split(['-', '_'])
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        HOST_LANGS
            .iter()
            .find(|(_, t, ..)| t.split('-').next() == Some(primary.as_str()))
            .map(|(l, ..)| *l)
    }

    /// A Windows LANGID (`GetUserDefaultUILanguage`) by its primary language; English for others.
    pub fn from_langid(id: u16) -> Self {
        match id & 0x3ff {
            0x1d => Self::Sv,
            0x16 => Self::PtBr,
            0x0a => Self::Es,
            0x07 => Self::De,
            0x0c => Self::Fr,
            0x15 => Self::Pl,
            _ => Self::En,
        }
    }

    fn column(self) -> Option<usize> {
        match self {
            Self::En => None,
            Self::Sv => Some(0),
            Self::PtBr => Some(1),
            Self::Es => Some(2),
            Self::De => Some(3),
            Self::Fr => Some(4),
            Self::Pl => Some(5),
        }
    }
}

/// The sentence in `lang`, or the English when the table has none.
pub fn tr(lang: HostLang, en: &str) -> &str {
    let Some(col) = lang.column() else {
        return en;
    };
    TABLE
        .iter()
        .find(|(k, _)| *k == en)
        .map_or(en, |(_, row)| row[col])
}

/// [`tr`] with `{0}`, `{1}`... filled in.
pub fn trf(lang: HostLang, en: &str, args: &[&dyn Display]) -> String {
    fill(
        tr(lang, en),
        &args.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
    )
}

fn fill(template: &str, args: &[String]) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut rest = template;
    while let Some(at) = rest.find('{') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        match after
            .find('}')
            .and_then(|end| after[..end].parse::<usize>().ok().map(|n| (n, end)))
        {
            Some((n, end)) if n < args.len() => {
                out.push_str(&args[n]);
                rest = &after[end + 1..];
            }
            _ => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// A sentence made elsewhere in English (an error from making or starting a server): the same
/// sentence in the table, or a sentence with `{n}` parts that matches it.
pub fn tx(lang: HostLang, text: &str) -> String {
    let Some(col) = lang.column() else {
        return text.to_owned();
    };
    if let Some((_, row)) = TABLE.iter().find(|(k, _)| *k == text) {
        return row[col].to_owned();
    }
    for (k, row) in TABLE.iter() {
        if let Some(args) = match_template(k, text) {
            return fill(row[col], &args);
        }
    }
    text.to_owned()
}

/// The parts of `text` that stand for `{0}`, `{1}`... in `key`, if `text` is `key` filled in.
fn match_template(key: &str, text: &str) -> Option<Vec<String>> {
    let mut fixed = Vec::new();
    let mut order = Vec::new();
    let mut rest = key;
    while let Some(at) = rest.find('{') {
        let end = rest[at..].find('}')? + at;
        order.push(rest[at + 1..end].parse::<usize>().ok()?);
        fixed.push(&rest[..at]);
        rest = &rest[end + 1..];
    }
    fixed.push(rest);
    if order.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    if !go(&fixed, text, &mut parts) {
        return None;
    }
    let mut args = vec![String::new(); order.iter().max().map_or(0, |m| m + 1)];
    for (n, part) in order.iter().zip(parts) {
        args[*n] = part;
    }
    Some(args)
}

/// `fixed[0]` hole `fixed[1]` hole ... `fixed[last]`; each hole at least one character.
fn go(fixed: &[&str], text: &str, parts: &mut Vec<String>) -> bool {
    let Some(rest) = text.strip_prefix(fixed[0]) else {
        return false;
    };
    if fixed.len() == 1 {
        return rest.is_empty();
    }
    let next = fixed[1];
    for (i, _) in rest.char_indices().skip(1).chain([(rest.len(), ' ')]) {
        if rest[i..].starts_with(next) {
            parts.push(rest[..i].to_owned());
            if go(&fixed[1..], &rest[i..], parts) {
                return true;
            }
            parts.pop();
        }
    }
    false
}

/// Where the picked language is kept.
pub fn saved_path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    Some(
        PathBuf::from(base)
            .join("AmericasM")
            .join("host-language.txt"),
    )
}

/// The language picked on the page, else `system` (Windows' display language, which the
/// launcher reads with `GetUserDefaultUILanguage` and [`HostLang::from_langid`]).
pub fn current(system: HostLang) -> HostLang {
    saved_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .filter(|s| s.len() <= 16)
        .and_then(|s| HostLang::from_tag(&s))
        .unwrap_or(system)
}

/// Keeps the pick for the next start.
pub fn save(lang: HostLang) -> std::io::Result<()> {
    let Some(path) = saved_path() else {
        return Ok(());
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, format!("{}\n", lang.tag()))
}

/// English sentence and its Svenska, Português (BR), Español, Deutsch, Français and Polski.
static TABLE: &[(&str, [&str; 6])] = &[
    (
        "Host a Server",
        [
            "Kör en server",
            "Hospedar um servidor",
            "Alojar un servidor",
            "Server hosten",
            "Héberger un serveur",
            "Hostuj serwer",
        ],
    ),
    (
        "Run your own AmericasM server on this PC. You and your friends join it like any other server.",
        [
            "Kör din egen AmericasM-server på den här datorn. Du och dina vänner går med som på vilken server som helst.",
            "Rode seu próprio servidor AmericasM neste PC. Você e seus amigos entram nele como em qualquer outro servidor.",
            "Ejecuta tu propio servidor de AmericasM en este PC. Tú y tus amigos entráis como en cualquier otro servidor.",
            "Betreibe deinen eigenen AmericasM-Server auf diesem PC. Du und deine Freunde treten bei wie auf jedem anderen Server.",
            "Faites tourner votre propre serveur AmericasM sur ce PC. Vos amis et vous le rejoignez comme n'importe quel autre serveur.",
            "Uruchom własny serwer AmericasM na tym komputerze. Ty i znajomi dołączacie do niego jak do każdego innego serwera.",
        ],
    ),
    (
        "Language",
        ["Språk", "Idioma", "Idioma", "Sprache", "Langue", "Język"],
    ),
    (
        "Your servers",
        [
            "Dina servrar",
            "Seus servidores",
            "Tus servidores",
            "Deine Server",
            "Vos serveurs",
            "Twoje serwery",
        ],
    ),
    (
        "Running · {0} of {1} players · {2}",
        [
            "Körs · {0} av {1} spelare · {2}",
            "Rodando · {0} de {1} jogadores · {2}",
            "En marcha · {0} de {1} jugadores · {2}",
            "Läuft · {0} von {1} Spielern · {2}",
            "En marche · {0} joueurs sur {1} · {2}",
            "Działa · {0} z {1} graczy · {2}",
        ],
    ),
    (
        "just started",
        [
            "nyss startad",
            "acabou de iniciar",
            "recién iniciado",
            "gerade gestartet",
            "vient de démarrer",
            "właśnie uruchomiony",
        ],
    ),
    (
        "up {0} min",
        [
            "igång i {0} min",
            "no ar há {0} min",
            "activo desde hace {0} min",
            "seit {0} Min. online",
            "en ligne depuis {0} min",
            "działa od {0} min",
        ],
    ),
    (
        "up {0} h {1} min",
        [
            "igång i {0} h {1} min",
            "no ar há {0} h {1} min",
            "activo desde hace {0} h {1} min",
            "seit {0} Std. {1} Min. online",
            "en ligne depuis {0} h {1} min",
            "działa od {0} h {1} min",
        ],
    ),
    (
        "Starting...",
        [
            "Startar...",
            "Iniciando...",
            "Iniciando...",
            "Startet...",
            "Démarrage...",
            "Uruchamianie...",
        ],
    ),
    (
        "Stopped",
        [
            "Stoppad",
            "Parado",
            "Detenido",
            "Gestoppt",
            "Arrêté",
            "Zatrzymany",
        ],
    ),
    (
        "{0}  ·  port {1}",
        [
            "{0}  ·  port {1}",
            "{0}  ·  porta {1}",
            "{0}  ·  puerto {1}",
            "{0}  ·  Port {1}",
            "{0}  ·  port {1}",
            "{0}  ·  port {1}",
        ],
    ),
    (
        "Join my server",
        [
            "Gå med i min server",
            "Entrar no meu servidor",
            "Entrar en mi servidor",
            "Meinem Server beitreten",
            "Rejoindre mon serveur",
            "Dołącz do mojego serwera",
        ],
    ),
    (
        "Control panel",
        [
            "Kontrollpanel",
            "Painel de controle",
            "Panel de control",
            "Admin-Panel",
            "Panneau de contrôle",
            "Panel sterowania",
        ],
    ),
    (
        "Invite friends",
        [
            "Bjud in vänner",
            "Convidar amigos",
            "Invitar amigos",
            "Freunde einladen",
            "Inviter des amis",
            "Zaproś znajomych",
        ],
    ),
    (
        "Stop",
        [
            "Stoppa",
            "Parar",
            "Detener",
            "Stoppen",
            "Arrêter",
            "Zatrzymaj",
        ],
    ),
    (
        "Start",
        [
            "Starta",
            "Iniciar",
            "Iniciar",
            "Starten",
            "Démarrer",
            "Uruchom",
        ],
    ),
    (
        "Open folder",
        [
            "Öppna mapp",
            "Abrir pasta",
            "Abrir carpeta",
            "Ordner öffnen",
            "Ouvrir le dossier",
            "Otwórz folder",
        ],
    ),
    (
        "Edit config",
        [
            "Redigera konfiguration",
            "Editar configuração",
            "Editar configuración",
            "Konfiguration bearbeiten",
            "Modifier la configuration",
            "Edytuj konfigurację",
        ],
    ),
    (
        "Allow through firewall",
        [
            "Tillåt genom brandväggen",
            "Liberar no firewall",
            "Permitir en el firewall",
            "In der Firewall erlauben",
            "Autoriser dans le pare-feu",
            "Zezwól w zaporze",
        ],
    ),
    (
        "Friends on your Wi-Fi join with Invite friends. Friends over the internet need UDP port 30120 and TCP port 30122 open on your router, or a VPS. Guide: docs/START_HERE.md on the AmericasM GitHub page.",
        [
            "Vänner på ditt wifi går med via Bjud in vänner. Vänner via internet behöver UDP-port 30120 och TCP-port 30122 öppna i din router, eller en VPS. Guide: docs/START_HERE.md på AmericasM:s GitHub-sida.",
            "Amigos no seu Wi-Fi entram com Convidar amigos. Amigos pela internet precisam das portas UDP 30120 e TCP 30122 abertas no roteador, ou de uma VPS. Guia: docs/START_HERE.md na página do AmericasM no GitHub.",
            "Los amigos en tu Wi-Fi entran con Invitar amigos. Los amigos por internet necesitan los puertos UDP 30120 y TCP 30122 abiertos en tu router, o un VPS. Guía: docs/START_HERE.md en la página de AmericasM en GitHub.",
            "Freunde in deinem WLAN treten über Freunde einladen bei. Freunde über das Internet brauchen UDP-Port 30120 und TCP-Port 30122 offen im Router, oder einen VPS. Anleitung: docs/START_HERE.md auf der GitHub-Seite von AmericasM.",
            "Les amis sur votre Wi-Fi rejoignent avec Inviter des amis. Les amis via Internet ont besoin des ports UDP 30120 et TCP 30122 ouverts sur votre box, ou d'un VPS. Guide : docs/START_HERE.md sur la page GitHub d'AmericasM.",
            "Znajomi w twojej sieci Wi-Fi dołączają przez Zaproś znajomych. Znajomi przez internet potrzebują otwartych portów UDP 30120 i TCP 30122 na routerze albo VPS. Poradnik: docs/START_HERE.md na stronie AmericasM na GitHubie.",
        ],
    ),
    (
        "Make a new server",
        [
            "Skapa en ny server",
            "Criar um novo servidor",
            "Crear un servidor nuevo",
            "Neuen Server erstellen",
            "Créer un nouveau serveur",
            "Utwórz nowy serwer",
        ],
    ),
    (
        "How do you want to set up your server?",
        [
            "Hur vill du ställa in din server?",
            "Como você quer configurar seu servidor?",
            "¿Cómo quieres configurar tu servidor?",
            "Wie möchtest du deinen Server einrichten?",
            "Comment voulez-vous configurer votre serveur ?",
            "Jak chcesz skonfigurować serwer?",
        ],
    ),
    (
        "Easy",
        ["Enkel", "Fácil", "Fácil", "Einfach", "Simple", "Prosty"],
    ),
    (
        "Three short choices in plain words. Best if you haven't run a server before.",
        [
            "Tre korta val med enkla ord. Bäst om du inte har kört en server förut.",
            "Três escolhas rápidas em palavras simples. Ideal se você nunca rodou um servidor.",
            "Tres elecciones cortas con palabras sencillas. Lo mejor si nunca has tenido un servidor.",
            "Drei kurze Entscheidungen in einfachen Worten. Am besten, wenn du noch nie einen Server betrieben hast.",
            "Trois choix rapides en mots simples. Idéal si vous n'avez jamais fait tourner de serveur.",
            "Trzy krótkie wybory prostymi słowami. Najlepsze, jeśli nigdy nie prowadziłeś serwera.",
        ],
    ),
    (
        "Advanced",
        [
            "Avancerad",
            "Avançado",
            "Avanzado",
            "Erweitert",
            "Avancé",
            "Zaawansowany",
        ],
    ),
    (
        "You pick the folder and every number. Then edit the config file by hand.",
        [
            "Du väljer mappen och alla siffror. Sedan redigerar du konfigurationsfilen för hand.",
            "Você escolhe a pasta e todos os números. Depois edita o arquivo de configuração à mão.",
            "Eliges la carpeta y todos los números. Después editas el archivo de configuración a mano.",
            "Du wählst den Ordner und alle Zahlen. Dann bearbeitest du die Konfigurationsdatei von Hand.",
            "Vous choisissez le dossier et chaque nombre. Puis vous modifiez le fichier de configuration à la main.",
            "Wybierasz folder i wszystkie liczby. Potem ręcznie edytujesz plik konfiguracyjny.",
        ],
    ),
    (
        "Server name (sv_hostname)",
        [
            "Servernamn (sv_hostname)",
            "Nome do servidor (sv_hostname)",
            "Nombre del servidor (sv_hostname)",
            "Servername (sv_hostname)",
            "Nom du serveur (sv_hostname)",
            "Nazwa serwera (sv_hostname)",
        ],
    ),
    (
        "What is your server called?",
        [
            "Vad heter din server?",
            "Qual é o nome do seu servidor?",
            "¿Cómo se llama tu servidor?",
            "Wie heißt dein Server?",
            "Comment s'appelle votre serveur ?",
            "Jak nazywa się twój serwer?",
        ],
    ),
    (
        "Starter (preset and recipe)",
        [
            "Start (förinställning och recept)",
            "Base (preset e receita)",
            "Base (preajuste y receta)",
            "Starter (Preset und Rezept)",
            "Base (préréglage et recette)",
            "Start (preset i przepis)",
        ],
    ),
    (
        "What kind of server?",
        [
            "Vilken sorts server?",
            "Que tipo de servidor?",
            "¿Qué tipo de servidor?",
            "Was für ein Server?",
            "Quel type de serveur ?",
            "Jaki to serwer?",
        ],
    ),
    (
        "Freeroam",
        [
            "Freeroam",
            "Mundo livre",
            "Mundo libre",
            "Freeroam",
            "Exploration libre",
            "Swobodna gra",
        ],
    ),
    (
        "Roleplay",
        [
            "Rollspel",
            "Roleplay",
            "Roleplay",
            "Roleplay",
            "Jeu de rôle",
            "Roleplay",
        ],
    ),
    (
        "Game modes",
        [
            "Spellägen",
            "Modos de jogo",
            "Modos de juego",
            "Spielmodi",
            "Modes de jeu",
            "Tryby gry",
        ],
    ),
    ("Empty", ["Tom", "Vazio", "Vacío", "Leer", "Vide", "Pusty"]),
    (
        "Drive, explore and chat.",
        [
            "Kör, utforska och chatta.",
            "Dirija, explore e converse.",
            "Conduce, explora y chatea.",
            "Fahren, erkunden und chatten.",
            "Conduisez, explorez et discutez.",
            "Jeździj, zwiedzaj i rozmawiaj.",
        ],
    ),
    (
        "Characters, jobs, money, houses and cars.",
        [
            "Karaktärer, jobb, pengar, hus och bilar.",
            "Personagens, empregos, dinheiro, casas e carros.",
            "Personajes, trabajos, dinero, casas y coches.",
            "Charaktere, Jobs, Geld, Häuser und Autos.",
            "Personnages, métiers, argent, maisons et voitures.",
            "Postacie, prace, pieniądze, domy i auta.",
        ],
    ),
    (
        "Races and deathmatch with a vote.",
        [
            "Race och deathmatch med omröstning.",
            "Corridas e deathmatch com votação.",
            "Carreras y deathmatch con votación.",
            "Rennen und Deathmatch mit Abstimmung.",
            "Courses et deathmatch avec un vote.",
            "Wyścigi i deathmatch z głosowaniem.",
        ],
    ),
    (
        "Nothing switched on. Build your own.",
        [
            "Inget påslaget. Bygg din egen.",
            "Nada ativado. Monte o seu.",
            "Nada activado. Crea el tuyo.",
            "Nichts eingeschaltet. Bau deinen eigenen.",
            "Rien d'activé. Construisez le vôtre.",
            "Nic nie jest włączone. Zbuduj własny.",
        ],
    ),
    (
        "Max players (sv_maxclients, 1 to 1024)",
        [
            "Max antal spelare (sv_maxclients, 1 till 1024)",
            "Máximo de jogadores (sv_maxclients, 1 a 1024)",
            "Máximo de jugadores (sv_maxclients, de 1 a 1024)",
            "Max. Spieler (sv_maxclients, 1 bis 1024)",
            "Joueurs max. (sv_maxclients, de 1 à 1024)",
            "Maks. graczy (sv_maxclients, od 1 do 1024)",
        ],
    ),
    (
        "Folder (must be new or empty)",
        [
            "Mapp (måste vara ny eller tom)",
            "Pasta (precisa ser nova ou vazia)",
            "Carpeta (debe ser nueva o estar vacía)",
            "Ordner (muss neu oder leer sein)",
            "Dossier (nouveau ou vide)",
            "Folder (nowy lub pusty)",
        ],
    ),
    (
        "Ports, the control panel address and every other setting are in the config file: use Edit config after it is made, or the control panel's Advanced setup.",
        [
            "Portar, kontrollpanelens adress och alla andra inställningar finns i konfigurationsfilen: använd Redigera konfiguration när servern är skapad, eller Avancerad inställning i kontrollpanelen.",
            "Portas, o endereço do painel de controle e todas as outras configurações ficam no arquivo de configuração: use Editar configuração depois de criar, ou a configuração Avançada do painel de controle.",
            "Los puertos, la dirección del panel de control y todos los demás ajustes están en el archivo de configuración: usa Editar configuración después de crearlo, o la configuración Avanzada del panel de control.",
            "Ports, die Adresse des Admin-Panels und alle anderen Einstellungen stehen in der Konfigurationsdatei: Nutze danach Konfiguration bearbeiten oder die erweiterte Einrichtung im Admin-Panel.",
            "Les ports, l'adresse du panneau de contrôle et tous les autres réglages sont dans le fichier de configuration : utilisez Modifier la configuration une fois créé, ou la configuration avancée du panneau de contrôle.",
            "Porty, adres panelu sterowania i wszystkie inne ustawienia są w pliku konfiguracyjnym: po utworzeniu użyj Edytuj konfigurację albo zaawansowanej konfiguracji w panelu sterowania.",
        ],
    ),
    (
        "How many players at once?",
        [
            "Hur många spelare samtidigt?",
            "Quantos jogadores ao mesmo tempo?",
            "¿Cuántos jugadores a la vez?",
            "Wie viele Spieler gleichzeitig?",
            "Combien de joueurs en même temps ?",
            "Ilu graczy naraz?",
        ],
    ),
    (
        "64 is fine for most servers.",
        [
            "64 räcker för de flesta servrar.",
            "64 serve para a maioria dos servidores.",
            "64 vale para la mayoría de servidores.",
            "64 reicht für die meisten Server.",
            "64 convient à la plupart des serveurs.",
            "64 wystarczy większości serwerów.",
        ],
    ),
    (
        "It goes in {0}",
        [
            "Den hamnar i {0}",
            "Ele fica em {0}",
            "Se guarda en {0}",
            "Er kommt nach {0}",
            "Il sera dans {0}",
            "Trafi do {0}",
        ],
    ),
    (
        "Downloading the server",
        [
            "Laddar ner servern",
            "Baixando o servidor",
            "Descargando el servidor",
            "Server wird heruntergeladen",
            "Téléchargement du serveur",
            "Pobieranie serwera",
        ],
    ),
    (
        "Checking the download",
        [
            "Kontrollerar nedladdningen",
            "Verificando o download",
            "Comprobando la descarga",
            "Download wird geprüft",
            "Vérification du téléchargement",
            "Sprawdzanie pobranego pliku",
        ],
    ),
    (
        "Unpacking",
        [
            "Packar upp",
            "Descompactando",
            "Descomprimiendo",
            "Wird entpackt",
            "Décompression",
            "Rozpakowywanie",
        ],
    ),
    (
        "Setting up your server",
        [
            "Ställer in din server",
            "Configurando seu servidor",
            "Configurando tu servidor",
            "Dein Server wird eingerichtet",
            "Configuration de votre serveur",
            "Konfigurowanie serwera",
        ],
    ),
    (
        "Create server",
        [
            "Skapa server",
            "Criar servidor",
            "Crear servidor",
            "Server erstellen",
            "Créer le serveur",
            "Utwórz serwer",
        ],
    ),
    (
        "Create my server",
        [
            "Skapa min server",
            "Criar meu servidor",
            "Crear mi servidor",
            "Meinen Server erstellen",
            "Créer mon serveur",
            "Utwórz mój serwer",
        ],
    ),
    (
        "Switch to Easy",
        [
            "Byt till Enkel",
            "Mudar para Fácil",
            "Cambiar a Fácil",
            "Zu Einfach wechseln",
            "Passer en mode Simple",
            "Przełącz na Prosty",
        ],
    ),
    (
        "Switch to Advanced",
        [
            "Byt till Avancerad",
            "Mudar para Avançado",
            "Cambiar a Avanzado",
            "Zu Erweitert wechseln",
            "Passer en mode Avancé",
            "Przełącz na Zaawansowany",
        ],
    ),
    (
        "Downloads the server for version {0} from the official GitHub release and checks it against the release's checksums before anything is installed.",
        [
            "Laddar ner servern för version {0} från den officiella GitHub-releasen och kontrollerar den mot releasens kontrollsummor innan något installeras.",
            "Baixa o servidor da versão {0} da release oficial no GitHub e confere com os checksums da release antes de instalar qualquer coisa.",
            "Descarga el servidor de la versión {0} desde la release oficial de GitHub y lo comprueba con las sumas de verificación de la release antes de instalar nada.",
            "Lädt den Server für Version {0} aus dem offiziellen GitHub-Release herunter und prüft ihn mit den Prüfsummen des Releases, bevor etwas installiert wird.",
            "Télécharge le serveur de la version {0} depuis la release officielle sur GitHub et le vérifie avec les sommes de contrôle de la release avant toute installation.",
            "Pobiera serwer w wersji {0} z oficjalnego wydania na GitHubie i sprawdza go z sumami kontrolnymi wydania, zanim cokolwiek zostanie zainstalowane.",
        ],
    ),
    (
        "Max players must be a whole number from 1 to 1024.",
        [
            "Max antal spelare måste vara ett heltal från 1 till 1024.",
            "O máximo de jogadores precisa ser um número inteiro de 1 a 1024.",
            "El máximo de jugadores debe ser un número entero de 1 a 1024.",
            "Max. Spieler muss eine ganze Zahl von 1 bis 1024 sein.",
            "Le nombre max. de joueurs doit être un entier de 1 à 1024.",
            "Maks. liczba graczy musi być liczbą całkowitą od 1 do 1024.",
        ],
    ),
    (
        "Couldn't find your Documents folder. Use Advanced.",
        [
            "Hittade inte mappen Dokument. Använd Avancerad.",
            "Não foi possível encontrar sua pasta Documentos. Use Avançado.",
            "No se encontró tu carpeta Documentos. Usa Avanzado.",
            "Dein Ordner Dokumente wurde nicht gefunden. Nutze Erweitert.",
            "Impossible de trouver votre dossier Documents. Utilisez Avancé.",
            "Nie znaleziono folderu Dokumenty. Użyj trybu Zaawansowany.",
        ],
    ),
    (
        "Couldn't start making the server. Try again.",
        [
            "Kunde inte börja skapa servern. Försök igen.",
            "Não foi possível começar a criar o servidor. Tente de novo.",
            "No se pudo empezar a crear el servidor. Vuelve a intentarlo.",
            "Das Erstellen des Servers konnte nicht starten. Versuche es erneut.",
            "Impossible de commencer à créer le serveur. Réessayez.",
            "Nie udało się zacząć tworzenia serwera. Spróbuj ponownie.",
        ],
    ),
    (
        "Your server is ready. Starting it now.",
        [
            "Din server är klar. Startar den nu.",
            "Seu servidor está pronto. Iniciando agora.",
            "Tu servidor está listo. Iniciándolo ahora.",
            "Dein Server ist fertig. Er startet jetzt.",
            "Votre serveur est prêt. Démarrage en cours.",
            "Twój serwer jest gotowy. Uruchamiam go.",
        ],
    ),
    (
        "Starting. Its window shows what it is doing; keep it open.",
        [
            "Startar. Fönstret visar vad den gör; låt det vara öppet.",
            "Iniciando. A janela dele mostra o que está fazendo; deixe-a aberta.",
            "Iniciando. Su ventana muestra lo que hace; déjala abierta.",
            "Startet. Sein Fenster zeigt, was er tut; lass es offen.",
            "Démarrage. Sa fenêtre montre ce qu'il fait ; laissez-la ouverte.",
            "Uruchamianie. Jego okno pokazuje, co robi; nie zamykaj go.",
        ],
    ),
    (
        "The server saves and stops.",
        [
            "Servern sparar och stoppar.",
            "O servidor salva e para.",
            "El servidor guarda y se detiene.",
            "Der Server speichert und stoppt.",
            "Le serveur enregistre et s'arrête.",
            "Serwer zapisuje dane i się zatrzymuje.",
        ],
    ),
    (
        "The control panel is switched off in this server's config (web_panel_bind).",
        [
            "Kontrollpanelen är avslagen i den här serverns konfiguration (web_panel_bind).",
            "O painel de controle está desativado na configuração deste servidor (web_panel_bind).",
            "El panel de control está desactivado en la configuración de este servidor (web_panel_bind).",
            "Das Admin-Panel ist in der Konfiguration dieses Servers ausgeschaltet (web_panel_bind).",
            "Le panneau de contrôle est désactivé dans la configuration de ce serveur (web_panel_bind).",
            "Panel sterowania jest wyłączony w konfiguracji tego serwera (web_panel_bind).",
        ],
    ),
    (
        "Couldn't open your web browser.",
        [
            "Kunde inte öppna din webbläsare.",
            "Não foi possível abrir seu navegador.",
            "No se pudo abrir tu navegador.",
            "Dein Webbrowser konnte nicht geöffnet werden.",
            "Impossible d'ouvrir votre navigateur.",
            "Nie udało się otworzyć przeglądarki.",
        ],
    ),
    (
        "Copied your server's address for friends on your network.",
        [
            "Kopierade serverns adress för vänner på ditt nätverk.",
            "Endereço do servidor copiado para os amigos na sua rede.",
            "Dirección del servidor copiada para los amigos de tu red.",
            "Die Serveradresse für Freunde in deinem Netzwerk wurde kopiert.",
            "Adresse du serveur copiée pour les amis de votre réseau.",
            "Skopiowano adres serwera dla znajomych w twojej sieci.",
        ],
    ),
    (
        "Couldn't copy to the clipboard.",
        [
            "Kunde inte kopiera till urklipp.",
            "Não foi possível copiar para a área de transferência.",
            "No se pudo copiar al portapapeles.",
            "Kopieren in die Zwischenablage fehlgeschlagen.",
            "Impossible de copier dans le presse-papiers.",
            "Nie udało się skopiować do schowka.",
        ],
    ),
    (
        "Couldn't find this PC's network address. Friends use Direct Connect with your IP and port {0}.",
        [
            "Hittade inte den här datorns nätverksadress. Vänner använder Direktanslutning med din IP och port {0}.",
            "Não foi possível encontrar o endereço de rede deste PC. Os amigos usam Conexão direta com seu IP e a porta {0}.",
            "No se encontró la dirección de red de este PC. Tus amigos usan Conexión directa con tu IP y el puerto {0}.",
            "Die Netzwerkadresse dieses PCs wurde nicht gefunden. Freunde nutzen Direktverbindung mit deiner IP und Port {0}.",
            "Impossible de trouver l'adresse réseau de ce PC. Vos amis utilisent Connexion directe avec votre IP et le port {0}.",
            "Nie znaleziono adresu sieciowego tego komputera. Znajomi używają Połączenia bezpośredniego z twoim IP i portem {0}.",
        ],
    ),
    (
        "Couldn't open the folder.",
        [
            "Kunde inte öppna mappen.",
            "Não foi possível abrir a pasta.",
            "No se pudo abrir la carpeta.",
            "Der Ordner konnte nicht geöffnet werden.",
            "Impossible d'ouvrir le dossier.",
            "Nie udało się otworzyć folderu.",
        ],
    ),
    (
        "This server has no config file yet.",
        [
            "Den här servern har ingen konfigurationsfil än.",
            "Este servidor ainda não tem arquivo de configuração.",
            "Este servidor aún no tiene archivo de configuración.",
            "Dieser Server hat noch keine Konfigurationsdatei.",
            "Ce serveur n'a pas encore de fichier de configuration.",
            "Ten serwer nie ma jeszcze pliku konfiguracyjnego.",
        ],
    ),
    (
        "Couldn't open Notepad.",
        [
            "Kunde inte öppna Anteckningar.",
            "Não foi possível abrir o Bloco de Notas.",
            "No se pudo abrir el Bloc de notas.",
            "Der Editor konnte nicht geöffnet werden.",
            "Impossible d'ouvrir le Bloc-notes.",
            "Nie udało się otworzyć Notatnika.",
        ],
    ),
    (
        "If Windows asked and you said yes, friends on your network can now join.",
        [
            "Om Windows frågade och du svarade ja kan vänner på ditt nätverk nu gå med.",
            "Se o Windows perguntou e você disse sim, os amigos na sua rede já podem entrar.",
            "Si Windows preguntó y dijiste que sí, tus amigos de la red ya pueden entrar.",
            "Wenn Windows gefragt hat und du Ja gesagt hast, können Freunde in deinem Netzwerk jetzt beitreten.",
            "Si Windows a demandé et que vous avez dit oui, vos amis du réseau peuvent maintenant rejoindre.",
            "Jeśli Windows zapytał i się zgodziłeś, znajomi z twojej sieci mogą już dołączyć.",
        ],
    ),
    (
        "The firewall rule wasn't added.",
        [
            "Brandväggsregeln lades inte till.",
            "A regra do firewall não foi adicionada.",
            "No se añadió la regla del firewall.",
            "Die Firewall-Regel wurde nicht hinzugefügt.",
            "La règle de pare-feu n'a pas été ajoutée.",
            "Reguła zapory nie została dodana.",
        ],
    ),
    (
        "Give your server a name.",
        [
            "Ge din server ett namn.",
            "Dê um nome ao seu servidor.",
            "Ponle un nombre a tu servidor.",
            "Gib deinem Server einen Namen.",
            "Donnez un nom à votre serveur.",
            "Nadaj serwerowi nazwę.",
        ],
    ),
    (
        "Keep the name under 64 characters.",
        [
            "Håll namnet under 64 tecken.",
            "Use menos de 64 caracteres no nome.",
            "Usa menos de 64 caracteres en el nombre.",
            "Der Name muss unter 64 Zeichen bleiben.",
            "Gardez le nom sous 64 caractères.",
            "Nazwa musi mieć mniej niż 64 znaki.",
        ],
    ),
    (
        "The name can't contain quotes or backslashes.",
        [
            "Namnet får inte innehålla citattecken eller omvända snedstreck.",
            "O nome não pode ter aspas nem barras invertidas.",
            "El nombre no puede tener comillas ni barras invertidas.",
            "Der Name darf keine Anführungszeichen oder Backslashes enthalten.",
            "Le nom ne peut pas contenir de guillemets ni de barres obliques inverses.",
            "Nazwa nie może zawierać cudzysłowów ani ukośników wstecznych.",
        ],
    ),
    (
        "Max players must be between 1 and 1024.",
        [
            "Max antal spelare måste vara mellan 1 och 1024.",
            "O máximo de jogadores precisa estar entre 1 e 1024.",
            "El máximo de jugadores debe estar entre 1 y 1024.",
            "Max. Spieler muss zwischen 1 und 1024 liegen.",
            "Le nombre max. de joueurs doit être entre 1 et 1024.",
            "Maks. liczba graczy musi wynosić od 1 do 1024.",
        ],
    ),
    (
        "Pick a folder for the server.",
        [
            "Välj en mapp för servern.",
            "Escolha uma pasta para o servidor.",
            "Elige una carpeta para el servidor.",
            "Wähle einen Ordner für den Server.",
            "Choisissez un dossier pour le serveur.",
            "Wybierz folder dla serwera.",
        ],
    ),
    (
        "That folder isn't empty. Pick a new or empty folder.",
        [
            "Mappen är inte tom. Välj en ny eller tom mapp.",
            "Essa pasta não está vazia. Escolha uma pasta nova ou vazia.",
            "Esa carpeta no está vacía. Elige una carpeta nueva o vacía.",
            "Der Ordner ist nicht leer. Wähle einen neuen oder leeren Ordner.",
            "Ce dossier n'est pas vide. Choisissez un dossier nouveau ou vide.",
            "Ten folder nie jest pusty. Wybierz nowy lub pusty folder.",
        ],
    ),
    (
        "Couldn't download the checksums for {0}: {1}",
        [
            "Kunde inte ladda ner kontrollsummorna för {0}: {1}",
            "Não foi possível baixar os checksums de {0}: {1}",
            "No se pudieron descargar las sumas de verificación de {0}: {1}",
            "Prüfsummen für {0} konnten nicht heruntergeladen werden: {1}",
            "Impossible de télécharger les sommes de contrôle de {0} : {1}",
            "Nie udało się pobrać sum kontrolnych dla {0}: {1}",
        ],
    ),
    (
        "The {0} release has no checksum for the server package.",
        [
            "Releasen {0} har ingen kontrollsumma för serverpaketet.",
            "A release {0} não tem checksum para o pacote do servidor.",
            "La release {0} no tiene suma de verificación para el paquete del servidor.",
            "Das Release {0} hat keine Prüfsumme für das Serverpaket.",
            "La release {0} n'a pas de somme de contrôle pour le paquet du serveur.",
            "Wydanie {0} nie ma sumy kontrolnej pakietu serwera.",
        ],
    ),
    (
        "Couldn't download the server for {0}: {1}",
        [
            "Kunde inte ladda ner servern för {0}: {1}",
            "Não foi possível baixar o servidor de {0}: {1}",
            "No se pudo descargar el servidor de {0}: {1}",
            "Server für {0} konnte nicht heruntergeladen werden: {1}",
            "Impossible de télécharger le serveur pour {0} : {1}",
            "Nie udało się pobrać serwera dla {0}: {1}",
        ],
    ),
    (
        "The download is damaged or was changed (its checksum doesn't match). Nothing was installed. Try again.",
        [
            "Nedladdningen är skadad eller har ändrats (kontrollsumman stämmer inte). Inget installerades. Försök igen.",
            "O download está corrompido ou foi alterado (o checksum não confere). Nada foi instalado. Tente de novo.",
            "La descarga está dañada o fue modificada (la suma de verificación no coincide). No se instaló nada. Vuelve a intentarlo.",
            "Der Download ist beschädigt oder wurde verändert (Prüfsumme passt nicht). Nichts wurde installiert. Versuche es erneut.",
            "Le téléchargement est abîmé ou a été modifié (la somme de contrôle ne correspond pas). Rien n'a été installé. Réessayez.",
            "Pobrany plik jest uszkodzony lub zmieniony (suma kontrolna się nie zgadza). Nic nie zainstalowano. Spróbuj ponownie.",
        ],
    ),
    (
        "Pick a folder inside another folder.",
        [
            "Välj en mapp inuti en annan mapp.",
            "Escolha uma pasta dentro de outra pasta.",
            "Elige una carpeta dentro de otra carpeta.",
            "Wähle einen Ordner innerhalb eines anderen Ordners.",
            "Choisissez un dossier à l'intérieur d'un autre dossier.",
            "Wybierz folder wewnątrz innego folderu.",
        ],
    ),
    (
        "Couldn't make {0}: {1}",
        [
            "Kunde inte skapa {0}: {1}",
            "Não foi possível criar {0}: {1}",
            "No se pudo crear {0}: {1}",
            "{0} konnte nicht erstellt werden: {1}",
            "Impossible de créer {0} : {1}",
            "Nie udało się utworzyć {0}: {1}",
        ],
    ),
    (
        "Couldn't save the download: {0}",
        [
            "Kunde inte spara nedladdningen: {0}",
            "Não foi possível salvar o download: {0}",
            "No se pudo guardar la descarga: {0}",
            "Download konnte nicht gespeichert werden: {0}",
            "Impossible d'enregistrer le téléchargement : {0}",
            "Nie udało się zapisać pobranego pliku: {0}",
        ],
    ),
    (
        "Couldn't unpack: {0}",
        [
            "Kunde inte packa upp: {0}",
            "Não foi possível descompactar: {0}",
            "No se pudo descomprimir: {0}",
            "Entpacken fehlgeschlagen: {0}",
            "Impossible de décompresser : {0}",
            "Nie udało się rozpakować: {0}",
        ],
    ),
    (
        "The package has no americasm-server.exe. Nothing was installed.",
        [
            "Paketet har ingen americasm-server.exe. Inget installerades.",
            "O pacote não tem americasm-server.exe. Nada foi instalado.",
            "El paquete no tiene americasm-server.exe. No se instaló nada.",
            "Das Paket hat keine americasm-server.exe. Nichts wurde installiert.",
            "Le paquet n'a pas d'americasm-server.exe. Rien n'a été installé.",
            "Pakiet nie zawiera americasm-server.exe. Nic nie zainstalowano.",
        ],
    ),
    (
        "Couldn't set up the server: {0}",
        [
            "Kunde inte ställa in servern: {0}",
            "Não foi possível configurar o servidor: {0}",
            "No se pudo configurar el servidor: {0}",
            "Server konnte nicht eingerichtet werden: {0}",
            "Impossible de configurer le serveur : {0}",
            "Nie udało się skonfigurować serwera: {0}",
        ],
    ),
    (
        "Couldn't move the server into {0}: {1}",
        [
            "Kunde inte flytta servern till {0}: {1}",
            "Não foi possível mover o servidor para {0}: {1}",
            "No se pudo mover el servidor a {0}: {1}",
            "Server konnte nicht nach {0} verschoben werden: {1}",
            "Impossible de déplacer le serveur dans {0} : {1}",
            "Nie udało się przenieść serwera do {0}: {1}",
        ],
    ),
    (
        "The server doesn't answer yet. Wait a few seconds.",
        [
            "Servern svarar inte än. Vänta några sekunder.",
            "O servidor ainda não responde. Espere alguns segundos.",
            "El servidor aún no responde. Espera unos segundos.",
            "Der Server antwortet noch nicht. Warte ein paar Sekunden.",
            "Le serveur ne répond pas encore. Attendez quelques secondes.",
            "Serwer jeszcze nie odpowiada. Poczekaj kilka sekund.",
        ],
    ),
    (
        "The server didn't give a panel link. Type panel in the server window.",
        [
            "Servern gav ingen panellänk. Skriv panel i serverfönstret.",
            "O servidor não deu um link do painel. Digite panel na janela do servidor.",
            "El servidor no dio un enlace al panel. Escribe panel en la ventana del servidor.",
            "Der Server hat keinen Panel-Link geliefert. Tippe panel im Serverfenster.",
            "Le serveur n'a pas donné de lien vers le panneau. Tapez panel dans la fenêtre du serveur.",
            "Serwer nie podał linku do panelu. Wpisz panel w oknie serwera.",
        ],
    ),
    (
        "{0} has no americasm-server.exe.",
        [
            "{0} har ingen americasm-server.exe.",
            "{0} não tem americasm-server.exe.",
            "{0} no tiene americasm-server.exe.",
            "{0} hat keine americasm-server.exe.",
            "{0} n'a pas d'americasm-server.exe.",
            "{0} nie zawiera americasm-server.exe.",
        ],
    ),
    (
        "Couldn't start the server: {0}",
        [
            "Kunde inte starta servern: {0}",
            "Não foi possível iniciar o servidor: {0}",
            "No se pudo iniciar el servidor: {0}",
            "Server konnte nicht gestartet werden: {0}",
            "Impossible de démarrer le serveur : {0}",
            "Nie udało się uruchomić serwera: {0}",
        ],
    ),
    (
        "This server wasn't started from the launcher. Type quit in its window.",
        [
            "Den här servern startades inte från launchern. Skriv quit i dess fönster.",
            "Este servidor não foi iniciado pelo launcher. Digite quit na janela dele.",
            "Este servidor no se inició desde el launcher. Escribe quit en su ventana.",
            "Dieser Server wurde nicht über den Launcher gestartet. Tippe quit in seinem Fenster.",
            "Ce serveur n'a pas été démarré depuis le launcher. Tapez quit dans sa fenêtre.",
            "Ten serwer nie został uruchomiony z launchera. Wpisz quit w jego oknie.",
        ],
    ),
    (
        "Couldn't stop the server: {0}",
        [
            "Kunde inte stoppa servern: {0}",
            "Não foi possível parar o servidor: {0}",
            "No se pudo detener el servidor: {0}",
            "Server konnte nicht gestoppt werden: {0}",
            "Impossible d'arrêter le serveur : {0}",
            "Nie udało się zatrzymać serwera: {0}",
        ],
    ),
    (
        "Couldn't stop the server. Type quit in its window.",
        [
            "Kunde inte stoppa servern. Skriv quit i dess fönster.",
            "Não foi possível parar o servidor. Digite quit na janela dele.",
            "No se pudo detener el servidor. Escribe quit en su ventana.",
            "Server konnte nicht gestoppt werden. Tippe quit in seinem Fenster.",
            "Impossible d'arrêter le serveur. Tapez quit dans sa fenêtre.",
            "Nie udało się zatrzymać serwera. Wpisz quit w jego oknie.",
        ],
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn holes(s: &str) -> Vec<&str> {
        let mut v: Vec<&str> = s
            .match_indices('{')
            .filter_map(|(at, _)| {
                let end = s[at..].find('}')? + at;
                Some(&s[at..=end])
            })
            .collect();
        v.sort_unstable();
        v
    }

    #[test]
    fn every_language_has_every_sentence_with_the_same_parts() {
        let mut seen = std::collections::HashSet::new();
        for (en, row) in TABLE {
            assert!(seen.insert(*en), "{en} twice");
            for t in row {
                assert!(!t.trim().is_empty(), "empty for {en}");
                assert_eq!(holes(en), holes(t), "{en:?} -> {t:?}");
            }
        }
        assert!(TABLE.len() > 80);
    }

    #[test]
    fn languages_come_from_tags_and_windows() {
        assert_eq!(HostLang::from_tag("sv-SE"), Some(HostLang::Sv));
        assert_eq!(HostLang::from_tag("pt"), Some(HostLang::PtBr));
        assert_eq!(HostLang::from_tag("pt-BR\n"), Some(HostLang::PtBr));
        assert_eq!(HostLang::from_tag("de_AT"), Some(HostLang::De));
        assert_eq!(HostLang::from_tag("it"), None);
        assert_eq!(HostLang::from_langid(0x041d), HostLang::Sv);
        assert_eq!(HostLang::from_langid(0x0416), HostLang::PtBr);
        assert_eq!(HostLang::from_langid(0x0415), HostLang::Pl);
        assert_eq!(HostLang::from_langid(0x0410), HostLang::En);
        for (l, tag, ..) in HOST_LANGS {
            assert_eq!(HostLang::from_tag(tag), Some(l));
        }
    }

    #[test]
    fn sentences_are_translated_and_filled_in() {
        assert_eq!(tr(HostLang::Sv, "Host a Server"), "Kör en server");
        assert_eq!(tr(HostLang::En, "Host a Server"), "Host a Server");
        assert_eq!(tr(HostLang::De, "not in the table"), "not in the table");
        assert_eq!(
            trf(
                HostLang::Sv,
                "Running · {0} of {1} players · {2}",
                &[&3, &64, &"igång i 5 min"]
            ),
            "Körs · 3 av 64 spelare · igång i 5 min"
        );
        assert_eq!(
            tx(HostLang::Sv, "Couldn't start the server: access denied"),
            "Kunde inte starta servern: access denied"
        );
        assert_eq!(
            tx(HostLang::Fr, "Couldn't move the server into C:\\x: busy"),
            "Impossible de déplacer le serveur dans C:\\x : busy"
        );
        assert_eq!(
            tx(HostLang::Pl, "Give your server a name."),
            "Nadaj serwerowi nazwę."
        );
        assert_eq!(tx(HostLang::Es, "something else"), "something else");
    }

    /// Every sentence the Host page and its messages use is in the table.
    #[test]
    fn the_host_page_and_its_messages_are_translated() {
        let sources = [
            include_str!("launcher/host_page.rs"),
            include_str!("launcher/host.rs"),
        ];
        let mut missing = Vec::new();
        for src in sources {
            for marker in ["tr(", "trf("] {
                for (at, _) in src.match_indices(marker) {
                    let before = src[..at].chars().last().unwrap_or(' ');
                    if before.is_ascii_alphanumeric() || before == '_' || before == ':' {
                        continue;
                    }
                    let call = &src[at + marker.len()..];
                    let Some(q) = call.find('"') else { continue };
                    if call[..q].contains(')') || call[..q].contains(';') {
                        continue;
                    }
                    let s = &call[q + 1..];
                    let en = &s[..s.find('"').unwrap()];
                    if !TABLE.iter().any(|(k, _)| *k == en) {
                        missing.push(en.to_owned());
                    }
                }
            }
        }
        assert!(
            missing.is_empty(),
            "not in the Host page table: {missing:#?}"
        );
    }
}
