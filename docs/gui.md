# YoloForge Desktop

Native Desktop-Oberfläche für Linux, macOS und Windows in Rust mit egui und SDL3. Dark Theme und wahlweise
englische oder deutsche Bedienung, mit derselben Factory, denselben Runnern und denselben Daten wie die
nichtinteraktive CLI. Sessions werden direkt in der GUI angezeigt.

Release-Pakete enthalten die GUI und einen nativen Runner. Linux liefert zusätzlich
`factoryd` für die lokale Factory-Einrichtung mit. Unter macOS und Windows mit
einer bestehenden Factory verbinden; lokale Runner können auch dort durch die GUI
verwaltet werden. macOS-Pakete enthalten `YoloForge.app`, Windows-Pakete die `.exe`-Dateien.
Die Desktop-Pakete sind noch nicht herstellersigniert/notarisiert.
Details: [Runner-Installation](runner-installation.md), [CI und Releases](ci.md).

## Projektlogo

Projekte können optional ein eigenes Bild erhalten: beim Erstellen oder unter
**Projekt-Settings → Allgemein**. PNG, JPEG, WebP und GIF bis 16 MiB werden mittig
quadratisch zugeschnitten und als kleines PNG gespeichert. Das Logo erscheint vor
dem Projektnamen in der Projektauswahl, sowohl geschlossen als auch in der Liste.
Ersetzen und Entfernen werden erst mit dem Projekt gespeichert. Das Bild wird über
die Factory synchronisiert und bleibt mit den Cache-Daten auch offline sichtbar.

Das **+** rechts neben **Intents** öffnet den Dialog für einen neuen Intent. Die Zähler stehen links davon.

## Sprache und Begriffe

Unter **Factory settings → Language** bzw. **Factory-Settings → Sprache**
stehen **Auto**, **English** und **Deutsch** zur Auswahl. **Auto** ist auch für
bestehende Installationen der Standard: deutsche Systemsprache bedeutet Deutsch,
ansonsten wird Englisch verwendet. Die Wahl wird erst mit **Save / Speichern**
übernommen, lokal pro Gerät gespeichert und benötigt keinen Neustart oder
Serverzugang. Schließen der Settings behält die Auswahl als lokalen GUI-Entwurf.

Die Oberfläche verwendet in beiden Sprachen **Intent / Intents** statt
Aufgabe/Aufgaben. Factory, Runner, Agent-Namen und Fachbegriffe wie Settings,
Models, Provider, Skills, Sessions und Tools bleiben englisch. Nutzereingaben,
vorhandene Daten, Modellantworten und technische Serverausgaben werden nicht
übersetzt. API-, Datenbank- und interne Typnamen bleiben unverändert.

GUI-Texte liegen zentral in `crates/factory-gui/locales/messages.json` als
Paare `[Deutsch, English]`. `crate::tr!` liefert statische Labels oder formatierte
Texte; `build.rs` erzeugt die Makros, sodass Rust Formatargumente in beiden
Sprachen prüft. Die Katalogschlüssel sind stabil und dürfen ältere Begriffe
enthalten; sichtbar sind ausschließlich die jeweiligen Übersetzungen.

## Starten

```sh
cargo build --workspace --locked
cargo run --locked -p factory-gui --bin yoloforge-gui
```

Ohne konfigurierten Zugang erscheint die Verbindungsübersicht. Dort entweder
**Verbinden…** wählen und Serveradresse sowie Zugangstoken angeben oder eine
**Lokale Factory** starten. Bei aktiver Verbindung ist direkt in der Übersicht
nur **Trennen** verfügbar. Für entfernte Verbindungen ist HTTPS oder
ein lokaler SSH-Tunnel erforderlich. TLS-Prüfung und Hostschlüsselprüfung werden
nicht abgeschaltet.

Ein vorhandener Zugang kann  übergeben werden:

```sh
FACTORY_TOKEN_FILE=/absoluter/pfad/device.token \
  "$(python3 scripts/cargo_paths.py)/yoloforge-gui" --server https://factory.example
```

`FACTORY_TOKEN` und `FACTORY_TOKEN_FILE` nicht gleichzeitig setzen. Direkt im
Dialog eingegebene Tokens werden in einer privaten Datei unter
`$XDG_CONFIG_HOME/yoloforge/` (standardmäßig `~/.config/yoloforge/`) gespeichert.
Das Verzeichnis hat Rechte `0700`, die Tokendatei `0600`. Die Desktop-Einstellungen
merken sich nach erfolgreicher Anmeldung die Serveradresse und den Dateipfad,
nicht den Token selbst. Das gilt auch für einen per Umgebungsvariable
übergebenen Zugang. Beim nächsten Start ohne andere Serveradresse oder
Zugangsdaten wird die zuletzt bestätigte Verbindung automatisch wiederhergestellt.
Ein fehlgeschlagener Verbindungsversuch ersetzt den gespeicherten Zugang nicht.
Beim lokalen Start legt die Anwendung private Tokendateien an und
merkt sich nur deren Pfad. Der nächste Start kann diese Verbindung wiederverwenden.

### Lokale Factory

Eine frische GUI startet ohne Factory-Verbindung. **Lokale Factory** startet
Server, Runner und die passende OpenCode-Version aus dem Desktop-Binary.
Unter macOS steckt das Binary in `YoloForge.app`; unter Windows und Linux
sind keine weiteren ausführbaren Dateien neben der GUI nötig. Die GUI
entpackt die eingebettete Laufzeit in einen privaten Cache. Dafür sind weder
Docker noch eine separate Installation oder ein OpenCode-Download nötig.
Modellzugänge, externe Repositories und projektspezifische Tools werden bei
Bedarf weiter separat eingerichtet. Wird `YoloForge.app` aus Finder oder Dock gestartet,
übernimmt die GUI beim Start einmal den `PATH` der Login-Shell (`$SHELL -ilc`,
höchstens 5 s) und gibt ihn an Server, Runner und OpenCode weiter; so finden
Agenten und Claude Agent Werkzeuge wie `claude` in `~/.local/bin` oder Homebrew.
Aus einem Terminal gestartet bleibt dessen `PATH` unverändert. Gelingt die Abfrage
nicht (etwa mit tcsh, dessen Syntax abweicht), gilt der kurze `PATH` von macOS. Das
Factory-eigene OpenCode sucht Werkzeuge weiter in einem festen `PATH`, außer mit
`--claude-agent-config-dir`; bereits
laufende Runner übernehmen den neuen `PATH` erst nach einem Neustart.
Die Abfrage liest höchstens 1 MiB Shell-Ausgabe über eine nichtblockierende Pipe.
Ihre Prozessgruppe wird auch bei Erfolg beendet, damit Hintergrundjobs aus
Shell-Startdateien nicht weiterlaufen oder unbegrenzt Ausgaben schreiben.

Der lokale Start verwendet einen eigenen Datenbestand im lokalen
Benutzerdatenverzeichnis (`$XDG_DATA_HOME/yoloforge/local` bzw.
`~/.local/share/yoloforge/local` unter Linux) sowie `127.0.0.1:17433`.

- Vorhandene Server auf 7432 und die Daten des Entwicklungsskripts werden nicht verändert.
- Token, Runner-ID, SQLite-Daten und Journal bleiben erhalten.
- `factoryd.log` im lokalen Datenverzeichnis und `factory-runner.log` im jeweiligen
  Runner-Verzeichnis erklären Startfehler.
- Wenn das OpenCode des Runners beim Start beendet wird, nennt `factory-runner.log`
  den Exit-Status, den Loopback-Port und den Pfad zur privaten `opencode-startup.log`.
  Vor dem Teilen der Logs Zugangsdaten und vertrauliche Inhalte entfernen.
- Nur eine von derselben GUI gestartete lokale Factory wird wiederverwendet.
- Fremde Portbelegungen oder unpassende Zugangsdaten werden nicht übernommen.
- Beim Schließen der GUI enden die lokale Factory, ihre lokalen Runner und
  deren OpenCode-Dienste. Daten und Journale bleiben für den nächsten Start
  erhalten. Tab-Schließen und externe Factorys sind davon nicht betroffen.

### Lokale Runner verwalten

In **Infrastruktur** startet **Lokalen Runner starten** einen zusätzlichen Runner
auf dem Desktop-Rechner und verbindet ihn mit der aktuell ausgewählten Factory.
Zum erstmaligen Einrichten wird ein Factory-Admin-Zugang benötigt. Jeder Runner
bekommt eine eigene dauerhafte ID, ein Journal und einen widerrufbaren
Runner-Zugang; der Admin-Token wird nicht an den Runner weitergegeben.
Auch **Lokale Factory** startet automatisch einen solchen Runner.

Die Runner richten ihren eigenen verwalteten OpenCode-Server automatisch ein.
Sie verwenden die im GUI-Binary enthaltene OpenCode-Version. Bei einem
Workspace-Build ohne gebündelte Laufzeit wird sie bei Bedarf heruntergeladen.
Sie verwenden einen dauerhaft gespeicherten Loopback-Port und beziehen den
Modellkatalog von der Factory. Anbieter und Standardmodelle werden zentral in der Factory
eingerichtet. Die Factory muss den Modellzugang mit Runner-Zugang unterstützen
(GUI, Runner und Factory zusammen aktualisieren).

Ein lokaler Runner nutzt **Claude Agent (OpenCode)** mit dem Claude-Abo erst
nach einer ausdrücklichen Freigabe (`claude_agent_config_dir` in seiner
`managed-opencode.json`). Der Dialog **Claude Agent (OpenCode) hinzufügen**
zeigt direkt unter dem Namen die Factory und alle Runner als Checkboxen.
Mögliche lokale Freigaben sind standardmäßig angehakt und abwählbar, bestehende
Freigaben angehakt und gesperrt. Entfernte Dienste werden auf ihrem jeweiligen
Rechner eingerichtet. Erst **Speichern** gibt die Auswahl frei: Lokale Runner
werden nacheinander neu gestartet; die lokale Factory erhält ihre Freigabe
beim nächsten YoloForge-Start. Gespeichert wird nur der Ordnerpfad, kein Token.
Nur freigeben, wenn ausschließlich du die jeweiligen Dienste nutzt. Schritte:
[Claude Agent einrichten](managed-opencode.md#claude-agent-einrichten).

Die GUI speichert die Zuordnung unter
`~/.config/yoloforge/local-runners.json` bzw. `$XDG_CONFIG_HOME/yoloforge/`.
Private Zugangsdaten, Journal, OpenCode-Laufzeit und Log liegen unter
`$XDG_DATA_HOME/yoloforge/runners/<runner-id>/`; bereits vorhandene lokale
Factory-Runner behalten ihr bisheriges Verzeichnis. Nach erneutem Verbinden
werden vorhandene Prozesse wiederverwendet und fehlende Runner gestartet.
Ein Dateilock verhindert doppelte Verwaltung durch mehrere GUIs.

Der runde Neustart-Button links neben dem X öffnet **Runner neu starten**.
Mit Admin-Zugang wird die installierte `factory-runner`-Version neben der GUI
gestartet; nach einem Paket-Update wird so der alte Hintergrundprozess ersetzt.
ID, Zugang, Journal und Arbeitsdaten bleiben erhalten. Eingereihte Aufträge
dürfen warten, laufende oder ungeklärte Aufträge blockieren den Neustart.
Die Factory sperrt während des Wechsels neue Auftragsannahmen. Nach der
Bestätigung im Dialog zeigt nur die betroffene Runner-Kachel statt ihrer Details
eine animierte Ladeanzeige. Die Details kehren nach der Rückmeldung zurück, auch
bei einem Fehler. Erfolg wird erst nach Anmeldung der neu gestarteten Instanz
bestätigt. Ein gespeicherter Neustartauftrag kann nach einem GUI-Abbruch beim
nächsten Verbinden fortgesetzt werden; die temporäre Annahmesperre läuft nach
drei Minuten aus.

Nur GUI-verwaltete lokale Runner haben einen runden X-Button auf der rechten
oberen Kachelecke. Er öffnet eine Bestätigung; Entfernen stoppt den identifizierten
Runner mitsamt seinem verwalteten OpenCode, widerruft seinen Zugang und entfernt
ihn aus der lokalen Startliste. Laufende oder ungeklärte Aufträge blockieren das
Entfernen. Journale und Arbeitsdaten werden nicht gelöscht, historische
Serverdaten bleiben bestehen. GUI-Schließen allein beendet keine Runner.

Jede Infrastruktur-Kachel zeigt die gemeldete Version; beim Runner steht auch
die bekannte OpenCode-Version dabei. Client und Server zeigen zusätzlich ihr
Protokoll, soweit es gemeldet wurde. Ältere oder fremde Clients ohne Metadaten
werden ausdrücklich als unbekannt angezeigt.

Eine eigene Kompatibilitätszeile und Phosphor-Symbole auf den Verbindungen
unterscheiden kompatibel, eingeschränkt, blockiert und nicht bestätigt.
Entscheidend sind Protokoll und gemeldete Fähigkeiten, nicht gleiche
Versionsnummern. Der Tooltip nennt fehlende Fähigkeiten und betroffene Intents,
beispielsweise `YOLO-8` und `target-git-v2`. Offline bleiben bekannte Versionen
sichtbar, aber die Kompatibilität wird nicht als aktuell bestätigt dargestellt.
Die Kachel-Farbe zeigt die Verbindung; Warteschlange und Kompatibilität sind
davon getrennt.

Die Infrastruktur zeigt OpenCode direkt in der Runner-Kachel, ohne separate
Server-/Projektkacheln. Desktop- und Runner-Kacheln zeigen die von der Factory
beobachtete IP; hinter Proxies oder Tunneln kann dies deren IP sein. Bei älteren
Servern ohne IP-Angabe steht „IP unbekannt“. Desktop-IDs stehen nur in den Details.
Bei Android zeigt die Verbindungslinie auch dann eine Weltkugel, wenn nur
Android selbst den Internetweg meldet und die öffentliche Quell-IP unbekannt ist.
Die Meldung gilt nur bei aktuellem Kontakt und ersetzt keine IP-Angabe.
- Die Desktop-Präsenz verwendet eine dauerhafte lokale ID in `desktop-client-id`
  neben `desktop.json`. Neustarts, Neuverbindungen und lokale Verbindungsprüfungen
  verwenden dieselbe ID, auch bei gleichzeitig gestarteten GUI-Fenstern. Die ID
  ist keine Zugangsdaten-Datei; die serverseitige Trennung nach authentifiziertem
  Gerät bleibt bestehen. Einträge früherer Zufalls-IDs laufen noch nach fünf
  Minuten aus. Eine beschädigte Identitätsdatei wird nicht still ersetzt.
- OpenCode und seine Provider-Anmeldung müssen auf dem ausführenden Host vorhanden
  sein; der vorhandene Projekt-Einrichtungsweg startet dort bei Bedarf den nativen Service.

## Bedienung

### Verbindliche Designregeln

Die Nutzerregeln sind dauerhaft in `crates/factory-gui/AGENTS.md` festgehalten
und als gemeinsame Komponenten in `src/design.rs` umgesetzt: Textfelder mit
13/11 pt Innenabstand, gleich breite flache Navigationszeilen mit rechtsliegenden
Zählern sowie Dialoge mit 24 pt Innenabstand, 32 pt Zielabstand zum Fenster und
Schließen-X oben rechts. Funktionale Icons stammen aus Phosphor. Das Schließen
eines Dialogs erhält Entwürfe und beendet keine laufende Arbeit.
Buttons, Tabs und Menüs teilen sich dieselbe Hoverfarbe; Buttonrahmen entfallen.
Auch farbige Hauptaktionen verwenden beim Hover diese gemeinsame Farbe.
Trennlinien und neutrale Flächenrahmen sind eine hellere Variante des
blau-schwarzen Hintergrundtons, keine neutralgrauen Framework-Linien.

### Navigation

Die Breadcrumb bleibt als Seitenüberschrift erhalten. Die Inhaltsbereiche
wiederholen den Seitentitel nicht; fachliche Unterüberschriften und Dialogtitel
bleiben bestehen.

Im ersten Tab liegt die Verwaltung. Im Projektmenü steht **Overview** direkt
über **Intents**. **Infrastructure** und **Log** bleiben im globalen Factory-Bereich.
Das Hauptmenü ist 300 pt breit, seine gleich breiten Zeilen haben passende
Phosphor-Icons und kompakte 4-pt-Abstände.
Im eingeklappten Hauptmenü stehen **+ Chat** und **+ Intent** unter dem
Projektmenü und vor **Chats**; ausgeklappt bleiben sie an ihren Navigationszeilen.
Die Tabs im Gesamtheader zeigen ein
Fabrik-Icon für die Factory und das OpenCode-Terminal-Icon für Sessions.
Der Factory-Tab bleibt fest stehen. Session-Tabs nutzen die gesamte restliche
Breite und scrollen bei Überlauf weich und pixelweise über Pfeile, Mausrad oder
Trackpad. Am Rand angeschnittene Tabs zeigen, dass die Leiste weitergeht; es
werden keine ganzen Tabs seitenweise ausgetauscht.
Bei zugeordneten OpenCode-Sessions beginnt der Tabtitel mit der Intent-Nummer
und dem Intent-Titel (`YOLO-123: …`). Ist die Session aktiv, steht derselbe
Titel auch im Fenstertitel.
Links unten im Factory-Menü öffnet **Factory-Settings** direkt unter
**Infrastructure** den Einstellungsdialog mit
derselben Kopfzeilenstruktur, Schließen-X und Bereichsnavigation wie die
Projekteinstellungen:
links **Modell-Anbieter**, **Default-Modelle**, **Skills**, **MCPs** sowie
**Geräte und Zugänge**. Die Geräteverwaltung zeigt aktive Zugänge mit Name und
Rolle; ein Zugang wird direkt am Eintrag mit einer kurzen Bestätigung widerrufen.
Widerrufene Zugänge und technische Rohdaten werden nicht mehr aufgelistet.
Separate Bereiche für Einladungen, Widerruf, Desktop-Meldungen und offene
Zustellungen entfallen. Die Funktionsauswahl und Entwürfe
bleiben beim Schließen und Wiederöffnen erhalten.

Direkt neben der Projektwahl öffnet ein Icon das Menü mit **Neues Projekt …**,
**Projekteinstellungen …**, **Projekt pausieren**, **Verbrauch …** und **Projekt löschen …**.
**Verbrauch …** zeigt erfasste Ein- und Ausgabetokens insgesamt, das Datum der
ersten Messung und den Durchschnitt je Kalendertag seitdem. Fehlt das Messdatum,
wird der Durchschnitt ab dem Anlagedatum des Projekts berechnet.
Die Projekteinstellungen öffnen als zweispaltiger Dialog mit dem Projektnamen
im Titel. Änderungen an den Einstellungen bleiben beim Seitenwechsel erhalten.
**Speichern** im gemeinsamen Footer schreibt die Änderungen aus allen Bereichen
und schließt nach Bestätigung, **Abbrechen** oder Schließen fragt bei offenen
Änderungen nach. Projektlöschen verlangt den exakten Namen und die aktuelle
Revision; ausstehende oder angenommene Aufträge verhindern es. Das Projekt
verschwindet aus dem normalen Betrieb, Historie und Repository-Dateien bleiben erhalten.

Unter **Projekteinstellungen → Skills** können Factory-Admins importierte
Factory-Skills per Häkchen freigeben und die Version auswählen. Repository-Skills
aus dem Basisbranch lokal erreichbarer Git-Repositorys erscheinen im separaten
Abschnitt und lassen sich ebenfalls per Häkchen freigeben. Das erste
Speichern aktiviert die Freigabeliste; eine leere Liste gibt keine Skills frei.
Voraussetzung ist ein nativer verwalteter Runner.

Unter **Factory-Einstellungen → MCPs** öffnet **MCP hinzufügen**
einen Dialog für lokale oder entfernte MCPs. Nach dem Speichern erscheint der
Eintrag unter **Vorhandene MCPs**. Dort lässt er sich im selben Formular
bearbeiten oder nach Bestätigung löschen. Projektfreigaben müssen vor dem
Löschen entfernt werden.

Für lokale MCPs: Name, absoluter Programmpfad auf dem Runner,
Argumente einzeln und Runner-Zuordnung. Standardmäßig sind alle unterstützten
Runner aktiviert, auch später hinzugefügte. Abgewählte Runner bleiben als
ausdrückliche Ausnahmen deaktiviert; entfernte lokale Runner erscheinen nicht
mehr in der Auswahl. Bestehende Katalogeinträge erhalten ebenfalls diese
Automatik. Eine geänderte Zuordnung gilt ab dem nächsten Agentenstart auch für
bestehende Intents und Chats; laufende Agenten behalten ihre. Eine Session, die
ohne ein MCP begonnen hat, erhält es nach einer neuen Zuordnung erst, wenn ihre
MCP-Auswahl gespeichert wird. Die technische ID wird automatisch
erzeugt. In den Projekteinstellungen unter **MCPs**
gilt die Freigabe für den ganzen Server. Ein Häkchen am Eintrag macht ihn im
Aufgabendialog auswählbar. Dort öffnet der Button **MCPs** unten in der
Aktionszeile ein Checkbox-Menü; im Formular selbst steht keine MCP-Liste.
Bei neuen Aufgaben sind standardmäßig alle für das Projekt freigegebenen MCPs
aktiviert, auch wenn das Menü nicht geöffnet wird. Eigene Abwahlen bleiben im
Entwurf erhalten. Bereits als erforderlich gespeicherte MCPs bleiben
automatisch eingebunden, bis ihre Freigabe entfernt wird. Remote-MCPs zeigen
ihren Verbindungsstatus wie im Factory-Katalog an.
[Details und aktueller Umfang](integration-profiles.md).

**Gespeicherte Verbindung testen** startet einen lokalen MCP zur Prüfung auf
dem ausgewählten Runner, ohne ein Tool auszuführen.

Unter **Remote** Name und HTTPS-Endpunkt eingeben und **Authentifizierung
prüfen** wählen. Für einen offenen MCP erscheinen keine Zugangsdatenfelder.
Bei erkanntem OAuth ergänzt die Factory die Anbieter-URLs. Ohne öffentlichen
Factory-Callback meldet sich der Browser lokal bei der Desktop-GUI zurück.
Sind alle OAuth-Angaben verfügbar, öffnet sich der Browser. Unter dem
Prüfbutton zeigt YoloForge das Ergebnis an. Erst nach erfolgreicher
Prüfung kann der MCP gespeichert werden. Nur wenn keine
Methode eindeutig erkannt wird, erscheint das
Pulldown zur manuellen Auswahl, etwa für einen API-Key-Header. Schlüssel
werden maskiert eingegeben und nach dem Speichern nicht mehr angezeigt.
Die [OAuth-Einrichtung](integration-profiles.md) beschreibt die Voraussetzungen.

Die Authentifizierungsprüfung und **Gespeicherte Verbindung testen** führen
keine MCP-Tools aus. Die Freigabe erfolgt in den Projekteinstellungen unter
**MCPs**; eine Runner-Zuordnung ist dafür nicht nötig.

Unter **Factory-Einstellungen → Skills** können Admins eine
`SKILL.md` oder einen Skill-Ordner mit UTF-8-Begleitdateien importieren. Nach
der Auswahl zeigt die Vorschau die enthaltenen Dateien sowie Name und
Beschreibung aus der `SKILL.md`. Eine neue Version überschreibt die
alte nicht. In den **Erweiterten Projekteinstellungen → Skills**
wählt man pro Factory-Skill genau eine Version für den Implementer.

Im globalen Header öffnet die Factory-Anzeige die **Verbindungsübersicht** mit einer
Statusgrafik für Desktop und Factory sowie den direkten Aktionen
**Trennen** bzw. **Verbinden…** und **Lokale Factory**.
Runner-Symbole pulsieren, solange der Runner online ist und arbeitet: bei
Agentenläufen, deterministischen Schritten wie dem Speichern eines Checkpoints,
Releases oder Synchronisierungen. Aufträge in der Warteschlange und Agenten,
die auf eine Antwort warten, lösen kein Pulsieren aus. Die Aktivität kommt aus
dem globalen Presence-Abruf und bleibt beim Ansichts- und Projektwechsel sichtbar.
Ein Klick auf den Runner zeigt unter **Laufende Tätigkeiten** die aktuellen
Aufträge mit Projekt und, wo vorhanden, Intent-Referenz und Titel. Auch aktive
Releases und Synchronisierungen erscheinen dort. Die Liste aktualisiert sich
bei geöffnetem Fenster und ist nicht auf das ausgewählte Projekt beschränkt.
Falls die Factory nur Aktivitätszahlen meldet, lädt das Runner-Fenster laufende
Agentenaufträge aus der globalen Infrastruktur-API nach. Andere Auftragstypen
liefert die vollständige Liste einer aktuellen Factory.
Auf Android ist dieselbe Liste über den Runner in **Infrastructure** erreichbar.
Ein Klick auf die GUI-Version links unten öffnet den **About**-Dialog.

### Projekt-Overview

**Overview** zeigt den Aufgabenfluss des ausgewählten Projekts:
Orchestrator, Implementer, Validierung und Warten auf Abnahme. Beim Orchestrator zeigt
der Kartenstatus, ob ein Intent eingereiht ist, vorbereitet wird oder auf eine
Session wartet. Unter Validierung unterscheidet der Status zwischen Prüfung und
Übernahme, ohne Reviewer und Merger im Ablauf zusammenzulegen.
Ein Projektwechsel aktualisiert die Karten, Spaltenzähler und das Statussymbol
im Menü. Das blaue Zahnrad für aktive Arbeit hat Vorrang vor dem Abnahmehäkchen,
auch wenn eine andere Seite geöffnet ist. Rückfragen und Fehler haben weiterhin
Vorrang vor dem Zahnrad. Bloßes Warten
in der Queue oder auf eine Rückfrage sowie der Offline-Modus lösen ihn nicht aus.
Aufgabenkarten heben sich mit blauer Fläche und einem blauen Seitenakzent von
den neutralen Stationsköpfen ab. Sie tragen Phosphor-Icon, blaue Ticket-ID-Pill,
Titel und farbig gefüllte Status-Pill. Das Projekt ergibt sich aus der Ticket-ID;
sein vollständiger Name bleibt im Tooltip verfügbar. Die ID-Farbe kennzeichnet die
Aufgabe, nicht ihren Status: Entwürfe sind violett markiert, eingereihte/aktive
Aufgaben blau, Rückfragen und erforderliche Nutzeraktionen lila, Fehler rot und Erfolge grün.
Intent-Wartezustände sind zunächst blau und nach 1/5/15 Minuten gemäß
`shared/intent-states.tsv` gelb; Compaction-Abgleichen bleibt dauerhaft blau.
Die ruhende Statusuhr unterscheidet blaues Warten von aktiver Agentenarbeit.
Desktop und Android verwenden `state_changed_unix_ms`, nicht die letzte Aktualisierung;
Wiederholungen desselben Wartens setzen den Beginn nicht zurück. Geöffnete Ansichten
wechseln die Farbe lokal, ohne zusätzliche Status- oder externe Live-Abfragen.
Der Spaltenkopf zählt alle Intents dieser Station im ausgewählten Projekt.
Auf dem Desktop sind pro Station zunächst bis zu drei Karten sichtbar; der
Stapel klappt alle übrigen Karten der Station auf. Auf Android lässt sich jede
Station vertikal scrollen. Die Overview hat keine Seitenschalter. Rückfragen,
Fehler und aktive Intents stehen vor gewöhnlichen Warteschlangeneinträgen.

Rückfragen bleiben an ihrer Ausführungsstation mit lila Rückfrage-Icon und
pulsierendem Rand; Fehler bleiben sichtbar. Technisch abgeschlossene Intents
bleiben ohne Zeitlimit unter „Warten auf Abnahme“. Das Häkchen oben rechts auf
der Kachel, in der Intent-Liste und direkt rechts neben der Status-Pill im
OpenCode-Kopf schließt den Intent ab. In den separaten Intent-Details ist
„Intent abnehmen“ weiterhin im Menü verfügbar. Nach der Abnahme bleibt der
Intent als „Abgeschlossen“ im Archiv.
Ein Kartenklick öffnet die Aufgabe schreibgeschützt; der Kopf einer
Ausführungsstation öffnet die zugehörige Session.

Lichtimpulse auf aktiven Verbindungen, ein Heartbeat an aktiven Stationen und
kurze Kartenbewegungen zeigen beobachtete Aktivität, keinen geschätzten
Fortschritt. Animation lässt sich abschalten. Offline zeigt die Ansicht
den letzten Stand und hält die Bewegung an. Die Abnahme erfordert eine Verbindung zur Factory.

### Infrastructure

Die bisherige Overview heißt **Infrastructure**. Die schreibgeschützte Grafik
verknüpft Clients, den verbundenen Server, dessen Runner und gemeldete
OpenCode-Instanzen. Zähler unterscheiden aktive, auf Antworten wartende und
eingereihte Aufträge. Farben und Statusbeschriftungen zeigen Aktivität sowie
fehlende oder veraltete Beobachtungen. Hover zeigt Identität, Version,
Kontaktzeit, Zuordnung und aktuelle Sessions, aber keine Zugangstoken.
Die Legende steht unten. OpenCode-Instanzen desselben Projekts stehen automatisch
nebeneinander im gemeinsamen Graphen, ohne zusätzliche Gruppierungsoption.
Projektübergreifend genutzte Dienste erscheinen nur einmal in einer gemeinsam
beschrifteten Gruppe; Instanzen ohne Zuordnung separat.

Factory und Runner zeigen CPU und RAM direkt in ihrer Kachel: Dienst-CPU und
residenten Speicher inklusive Kindprozessen, dazu Host-CPU und belegten/gesamten
Host-RAM. 100 % Dienst-CPU entspricht einem logischen CPU-Kern; 100 % Host-CPU
entspricht allen Kernen. Gemeinsam genutzte Speicherseiten können bei der
Prozesssumme mehrfach gezählt werden. Separat betriebene Dienste wie der
PostgreSQL-Container gehören nicht zum Factory-Prozessbaum, sind aber in den
Hostwerten enthalten. Mehrere Runner auf demselben Host zeigen dieselben
Hostwerte; diese nicht addieren. Die Messung läuft alle fünf Sekunden außerhalb
der Anfrageverarbeitung und wird nur als flüchtige Präsenz übertragen.
Offline-/fehlende Messungen werden ausdrücklich markiert, nicht als 0 angezeigt.
Für die Anzeige GUI, Factory und Runner aktualisieren; neue Runner senden
Ressourcenwerte nur, wenn der Server die Unterstützung bei der Registrierung
bestätigt.

Desktop-Snapshots übertragen lange technische Ausführungs-Prompts nur als
Vorschau mit „…“. Die ursprüngliche Nutzereingabe bleibt vollständig. Vollständige
Ausführungsprofile sind weiterhin über die Laufdetails abrufbar; Archiv, Runner
und gespeicherte Originale werden nicht gekürzt. Die Anhangbereinigung läuft
separat in wiederaufnehmbaren, begrenzten Schritten. Blockierte Löschaufträge
werden höchstens einmal pro Minute neu geprüft; eine explizite Zuordnungsfreigabe
wird beim nächsten Hintergrundlauf berücksichtigt.

Client-Präsenz benötigt aktualisierte Clients und Server: Sie basiert auf
authentifizierten HTTP-Kontakten, ist nach 30 Sekunden veraltet und wird nach
fünf Minuten ausgeblendet. Sie wird nicht über einen Serverneustart hinweg als
live wiederhergestellt. Ältere Clients ohne Präsenzheader sind nicht einzeln
erkennbar. Registrierte Geräte sind nicht automatisch laufende Clients. Es wird
nur der aktuell verbundene Server dargestellt, kein unbekanntes Servernetzwerk.

Aufgaben-, Session- und Benachrichtigungslinks öffnen das konkrete Ziel.
OpenCode-Ansichten sind zusätzliche, wiederverwendete Tabs im Hauptfenster.
Aufeinanderfolgende Tool-Aufrufe werden mit Zählern zusammengefasst. `+` klappt die
Gruppe auf, `-` schließt sie wieder; geöffnet bleibt jeder Aufruf ein eigener Block.
Unter abgeschlossenen Antworten stehen Modell, Dauer und Ausgabetokens pro Sekunde,
soweit die Session diese Angaben liefert.
Ihre linke Sidebar ist standardmäßig 500 pt breit und bis auf 80 % der
Fensterbreite verstellbar. Sie zeigt ausschließlich Aufgaben und Fragen der
jeweiligen Session, einschließlich Folgeausführungen: älteste Ausführung zuerst, ihre
zugeordneten Aufgaben vor den daraus entstandenen Fragen. Aktualisierte Antworten
verändern diese Reihenfolge nicht. Noch nicht ausgeführte Folgeaufgaben erscheinen
nicht vorzeitig in der Sessionhistorie.
In der Sidebar trägt nur der aktuelle Intent oder die vorrangige offene Frage
eine Statusfarbe. Andere Status-Pills und **Beantwortet** im Verlauf sind grau.
Die ganze Box ist mit Hover und Zeigercursor anklickbar, ohne separaten Button.
Ein Klick zeigt Aufgaben schreibgeschützt beziehungsweise Fragen mit ihrer
Antwort an. Bei offenen oder abgelehnten Fragen öffnet er direkt den
bestehenden Antwortdialog für genau diese Frage. Eingereihte oder unklare
Antwortzustellungen erhalten keine zweite Sendeaktion. Die Session bleibt beim
Öffnen und Schließen dieser Dialoge im Hintergrund erhalten.
Fragenfenster zeigen ausschließlich verständliche **Frage**/**Antwort**-Paare,
bei mehreren Fragen mit Trennlinien. Auswahlantworten erscheinen mit ihrem
Anzeigenamen, Ja/Nein-Antworten und Berechtigungsentscheidungen als Klartext.
JSON, vollständige Metadaten und Exportaktionen gehören nicht in diese Fenster.
Listen, lange Dialoge und Archive scrollen unabhängig. Technische Originaldaten
bleiben in den jeweiligen Details zugänglich.

### Chats

**Chats** steht im Projektmenü vor **Intents** und **Overview** und zeigt die
offenen Chats des ausgewählten Projekts. Das blaue `+` neben **Chats** legt
einen Chat an und öffnet seinen Tab. Bis zum
ersten Prompt sind Runner, Modell und MCPs wählbar. Der Runner braucht eine
aktualisierte, verwaltete OpenCode-Installation.

Ein Chat arbeitet im dauerhaften Main-Arbeitsverzeichnis des runner-eigenen
Projekts. Der Runner bestimmt es aus seinem Workspace-Stammverzeichnis und der
Projekt-ID; Server und Clients übergeben keine gerätespezifischen Checkout-Pfade.
Persönliche Projektkopien und veraltete Pfadzuordnungen beeinflussen die Auswahl
nicht. Das gilt auf Windows und Linux für Start und Fortsetzung gleichermaßen.
Der Runner verwendet sein Repository unter `.project-sync/<Projekt-ID>` oder
ein vorhandenes journalisiertes verwaltetes Repository. Ein fehlender Projektstand
wird über den bestehenden Objekttransfer bereitgestellt. Das Main-Arbeitsverzeichnis
unter `.project-main/<Projekt-ID>` wird nur bei Bedarf angelegt, initial detached
am Basisbranch, damit Hintergrund-Sync seinen Index nicht verändert. Bestehende
Arbeitsverzeichnisse einschließlich Branch, Index und Änderungen bleiben unverändert.
Es gibt keine Worktrees je Chat/Prompt und keine automatischen Intents, Snapshots,
Commits, Checkpoints, Reviews oder Ergebnis-Publishes. Historische persönliche
Sessions bleiben samt Dateien und Verlauf erhalten; der nächste Prompt startet
eine neue native Session im Runner-Main statt die persönliche Session umzuziehen.
Der Agent darf Git nur auf ausdrücklichen Nutzerauftrag verwenden.
Berechtigungen werden direkt im Tab entschieden. Konkrete Bereitstellungsfehler
werden als Startfehler gemeldet, nicht als Aufforderung zur persönlichen Pfadzuordnung.
Bei größerem Umsetzungsbedarf bietet der Agent **Folge-Intent erstellen …** unter
seiner Antwort an. Der Link öffnet das normale Intent-Formular mit dem Briefing
aus dieser Antwort. Aktionslinks stehen nur unter der letzten abgeschlossenen
Antwort. Ein Klick deaktiviert den Link auf diesem Gerät dauerhaft mit
**[ausgeführt]**; ein weiterer Prompt oder die Archivierung entfernt ihn.
Interne Aktionslinks öffnen niemals den Browser.
Dieselbe Aktion im Session-Menü verwendet den letzten
verfügbaren Vorschlag oder lässt einen neuen aus dem Verlauf formulieren.
Dort lässt er sich bearbeiten, als Entwurf speichern oder einreihen. **Release
anlegen** öffnet das Release-Formular des Projekts mit dessen Standardwerten;
erst die Bestätigung startet das Release. Kleinere Konfigurationsänderungen,
Dokumentation und Spezifikationen bleiben im Chat möglich. Größere
Implementierungen empfiehlt der Agent als Folge-Intent. Wird dieser abgelehnt
oder die Ausführung im Chat ausdrücklich gewünscht, erledigt er sie direkt,
auch mit Tools wie Blender. Releases führt der Agent im Chat nicht selbst aus.
Es werden keine Git-Änderungen zum Folge-Intent übernommen. Der Chatabschluss
wartet weder auf Git noch auf das Kopieren der vollständigen Session-Historie;
OpenCode hält den nativen Verlauf, die Oberflächen lesen ihre Verlaufskopie
unabhängig im Hintergrund. Nachdem die Factory
den Intent eingereiht oder als Entwurf gespeichert hat, fragt ein Dialog,
ob der Chat archiviert werden soll. Ohne Bestätigung bleibt er offen und
beschreibbar. Sein Verlauf und Arbeitsstand bleiben erhalten. Orchestrator und
Supervisor werten den Chat selbst nicht aus.
Chats und der Projekt-Engineer belegen keine Factory-Scheduler-Slots. Sobald
OpenCode den Prompt angenommen hat, ist er blau markiert. Während des Turns
steht **Überlege …** mit laufender Animation. Antwortfragmente, Zwischentexte
und Tool-Aufrufe erscheinen bereits während der Bearbeitung, auf Desktop und
Android. Danach steht **Eingabe nötig** in Lila.
Solange ein Folgeprompt noch auf seine native Verlaufsnachricht wartet, bleibt
sein Marker grau und der Status lautet **Sende Prompt an OpenCode** statt
**Überlege …**. Meldet der aktuelle Serverstatus bereits laufende Bearbeitung,
wird auch der Prompt blau, selbst wenn der lokale Startstatus noch älter ist.
Auch im Implementer-Tab erscheinen zugestellte Folgeprompts, Antwortfragmente
und laufende Tool-Aufrufe schon während des Turns, auf Desktop und Android.

Ein neuer Chat startet direkt eine eigene neue OpenCode-Session im vorhandenen
Projekt-Checkout. Es gibt keine Workspace-Vorbereitung und keine Worktree- oder
Session-Freigabe durch andere Aufträge. Andere Sessions beeinflussen den Start
nicht. Der Runner stellt den ersten Prompt nach dem Anlegen der Session im
selben Durchlauf zu, sofern kein Stopp oder keine Pause für diesen Chat vorliegt.

Das Tab-X schließt nur die Ansicht. Der Chat bleibt für weitere Prompts
verfügbar, solange er nicht archiviert oder gelöscht ist. Archivierte Chats
bleiben als Verlauf lesbar.

### Projekte

**Neues Projekt …** und **Projekteinstellungen → Allgemein** zeigen Name,
Projektkürzel und Projektquelle. Zur Auswahl stehen:

- **Factory-verwaltet** für ein neues, vom ausgewählten Runner verwaltetes
  Repository,
- **Lokaler Ordner** mit Eingabe oder Ordnerauswahl auf dem GUI-Gerät,
- **Pfad auf dem Runner** mit absolutem Runner-Pfad und Basisbranch,
- **Git-Repository** mit Repository-URL und Basisbranch.

Bei einem vorhandenen lokalen Git-Repository wird der ausgecheckte Branch
übernommen. Einen vorhandenen leeren Ordner initialisiert der Runner bei der
ersten Arbeitsbereichsvorbereitung als Git-Repository, ohne den Ordner zu
ersetzen. Nicht leere Ordner ohne Git-Repository werden nicht verändert.
Runner-Pfade werden nicht auf dem GUI-Gerät geöffnet oder geprüft. Git-Zugänge
müssen auf dem ausführenden Runner vorhanden sein; Zugangsdaten gehören nicht
in die Repository-URL.

Projekte haben keine feste Runner-Zuordnung. Neue Intents nutzen einen passenden
Online-Runner, sofern am Intent kein bestimmter Runner gewählt wurde.
Die Runner-Wahl eines Chats gilt für dessen Session; bestehende Arbeitsbereiche
behalten ihren Runner. Die Projektquelle lässt sich ändern, solange das Projekt
noch keine Arbeitsbereiche hat.

Unter **Projektmenü → Lokale Kopie** erhält jedes GUI-Gerät pro Projekt einen
eigenen Ordner, unabhängig von einem Runner. Ein leerer Ordner wird aus dem
Factory-Stand initialisiert; ein vorhandenes Repository wird nicht ersetzt.
Entfernen löst nur die Zuordnung und löscht keine Dateien. Auf dem Desktop
öffnet **Lokale Kopie** oben rechts denselben Dialog für das gerade angezeigte
Projekt. Die Sync-Anzeigen in der Kopfzeile beziehen sich nur auf dieses Projekt.

**Synchronisation** zeigt Runner und die registrierten Kopien aller GUIs mit
Name, Pfad und Commit. Der Abgleich vom Factory-Stand erfolgt automatisch, auch
nach einem GUI-Neustart. Eigene Commits und uncommittete Änderungen werden
automatisch als normaler Git-Commit bei der Factory eingereicht. Bei Dateikonflikten
übernimmt der Factory-Merger; anschließend übernimmt die GUI das integrierte
Ergebnis per Fast-Forward. Ein dauerhaft gespeicherter Upload-Beleg verhindert
mehrfache Übertragungen desselben Commits, auch nach einem Neustart.
**Lokale Änderungen einreichen** kann diesen automatischen Abgleich zusätzlich
sofort anstoßen. Er umfasst neue, nicht ignorierte Dateien und Löschungen.
Es gibt keine
Einzelauswahl pro Commit und kein automatisches Stash, Reset oder Verwerfen.

Nach dem Review zeigen Intents bis zur Integration **Wartet auf Integration** in Liste
und Overview. Sie sind erledigt, sobald ihr Ergebnis im Factory-Stand liegt;
offline Targets verzögern den Abschluss nicht. Laufende Integrationen und
Target-Abgleiche sind auch am Menüpunkt Synchronisierung als blaues, drehendes
Zahnrad sichtbar.
Ein abweichender lokaler Stand bleibt auch bei lokalen Änderungen als
**Lokale Kopie nicht synchron** sichtbar: im Tooltip des Statussymbols
und in der Sync-Ansicht, nicht in der Intent-Liste. Die Sync-Ansicht zeigt den
lokalen und den Factory-Commit getrennt. „Wartet auf Abnahme“ bestätigt nicht,
dass eine lokale Kopie den Factory-Stand bereits übernommen hat.

**Projekt-Merger öffnen** öffnet einen wiederverwendbaren OpenCode-Tab, etwa
**RUFL Merger**. Dieser arbeitet unabhängig vom ursprünglichen Intent-Runner
und behandelt höchstens einen Merge gleichzeitig pro Projekt. Prompts können
den Merger unterstützen oder zusätzliche Änderungen beauftragen. Sie werden
dauerhaft eingereiht, ohne einen laufenden Turn abzubrechen. Der Merger prüft
und committet seine Änderungen; Factory integriert die validierte Lösung ohne
zusätzliche manuelle Bestätigung. Technische Fehler stehen in der Diagnose,
konkrete Blocker und nächste Aktionen in der Oberfläche.

Projekt-Merger und Projekt-Engineer zeigen OpenCode, Git-Schritte und
Factory-Aktionen nach Zeit im selben Verlauf. Skriptläufe belegen eine eigene
Zeile, ihre Ausgabe öffnet sich in einem Logdialog. Übergaben nennen Absender,
Empfänger und Grund; Loglinks öffnen den zugehörigen Lauf. Der aktuelle
Integrationsstatus steht separat und wird nicht als Verlaufsereignis einsortiert.

### Aufgaben

Schlägt die Orchestrator-Vorbereitung fehl, zeigt **Orchestrator → Aktiv**
den fehlgeschlagenen Versuch mit Ursache; der erste Fehler eines Arbeitsbereichs
erscheint zusätzlich als Benachrichtigung und Toast. Die Aufgabe bleibt
eingereiht. Die Factory versucht die Vorbereitung nach einer Minute erneut,
auch nach einem Neustart. Fehlgeschlagene Modell-Auswertungen werden mit längeren
Abständen weiter versucht. Es muss kein neuer Auftrag angelegt werden.

Automatische Projektauswertungen erscheinen unter **Aktiv / Verlauf**, nicht als
offene Nutzeraufgaben. Beendete Auswertungen wechseln sofort in den Verlauf;
technische Wartezustände und automatische Wiederherstellung sind violett.
Ersetzte Orchestrator-Auswertungen ohne angenommenen Prompt werden automatisch
beendet, sobald kein aktiver Intent sie mehr benötigt. Historie und Sessions bleiben
erhalten. Arbeitsbereich-Vorbereitungen behalten ihre bisherige Archivierung.

**Eingereiht** heißt, dass der Orchestrator diesen Auftrag noch nicht prüft.
Danach zeigt die Aufgabenliste den aktuellen Schritt oder dass die Aufgabe
wartet, z. B. **Wird vorbereitet**, **Orchestrator prüft** oder **Blockiert**
bei fehlendem Projektmodell.

Im Aufgabendialog steht unter dem Prompt der **Verlauf** mit Zeitstempeln.
Fehler sind rot, Warnungen gelb und erfolgreiche Schritte grün. Der Verlauf
scrollt mit dem Dialog; ältere Einträge können nachgeladen werden.

Jedes Projekt hat ein eindeutiges Kürzel, jede serverseitig gespeicherte Aufgabe
eine dauerhafte Ticketnummer, z. B. **TEST-1** oder **WOAI-1**. Das Kürzel wird
beim Einrichten angegeben (leer = aus dem Namen ableiten) und über
**Projekteinstellungen → Allgemein → Projektkürzel** geändert: 1–10 ASCII-Buchstaben/Ziffern,
beginnend mit einem Buchstaben; Kleinbuchstaben werden großgeschrieben.
Ein neuer Präfix ändert bestehende Referenzen, aber nie deren laufende Zahlen.
Frühere Kürzel bleiben für dasselbe Projekt reserviert.

Die Zählung gilt pro Projekt, einschließlich Entwürfen und technischen Tickets.
Bearbeiten, Freigeben und Archivieren vergeben keine neue Nummer. Lokale, noch
nicht gespeicherte Entwürfe bekommen keine erfundene Nummer. Bestehende Aufgaben
werden bei Servermigration 34 einmalig nach Erstellungszeit/Einfügereihenfolge
nummeriert. Nummernvergabe, Aufgabe und Request-Replay liegen in derselben
SQLite-Transaktion; Neustarts und gleichzeitige Clients erzeugen keine Duplikate.
Der Prompttext selbst bleibt unverändert.

Ticketnummern stehen vor dem Aufgabentext, wo möglich als neutrale Pill in Listen,
Fragen-Karten, Benachrichtigungen und Session-Sidebar; in Dialogtiteln und
Kontextzeilen als Präfix. Aufgaben und Fragen sind auch über die Nummer suchbar.
Projektwahl und Projektdialoge zeigen bzw. bearbeiten das Kürzel. Für diese
Funktion müssen Server und GUI aktualisiert werden; ältere Server liefern
keine Ticketnummern.

Die Aufgabenliste besteht aus flachen, rahmenlosen Zeilen mit dezenter Fläche
und nur 2 pt Rundung. Sobald für den Intent ein erfolgreiches Agenten-Ergebnis
vorliegt, ersetzt dessen Vorschau den bisherigen Prompt-Titel in der Liste,
der Overview und den Session-Bezügen. Der vollständige Ergebnistext ist im
schreibgeschützten Intent-Dialog neben dem unveränderten Originalprompt verfügbar.
Die Liste zeigt den Status rechts oben als Pill und darunter die Anzahl der Anhänge
(Bilder und Dateien) sowie in einer eigenen Zeile das Erstellungsdatum.
Entwürfe tragen die Pill **Draft**. Ein Klick auf die Karte öffnet online direkt
das vorausgefüllte Formular für Intents. **Entwurf verwalten** öffnet die
Detailansicht mit weiteren Aktionen. Rechts unten erscheint **OpenCode anzeigen**,
sobald eine Session nachgewiesen ist; andernfalls **Bearbeiten**, solange die
Factory noch keine Verarbeitung begonnen hat. Details, Prompt-Auszüge und
Anhangvorschauen werden in der Liste nicht zusätzlich eingeblendet.

**Anzeigen** steht immer links neben der jeweiligen Aktion und öffnet denselben
Aufgabendialog schreibgeschützt: vollständiger, kopierbarer Prompt und passive
Anhangvorschauen, aber keine Änderungen, Entfernen-X, Dateiauswahl oder
Speicher-/Einreihen-Aktionen. Das Anzeigen reserviert keine Aufgabe und verändert
keine lokalen Entwürfe oder offenen Zustellungen. Fehlende Anhangbytes werden
getrennt per GET geladen; offline bleibt der bekannte Auftragstext lesbar.

**Bearbeiten** lädt bei einem eingereihten Intent den vollständigen Stand, ohne
ihn aus der Queue zu nehmen. Beim Speichern prüft die Factory atomar, ob der
Intent noch bearbeitbar und die Revision unverändert ist. Hat die Factory bereits
mit der Verarbeitung begonnen, bleibt die lokale Änderung erhalten; sie ändert
den laufenden Intent nicht. Nur **Aus der Queue nehmen** macht den Intent vor der
Übernahme zum Entwurf. **Einreihen** gibt einen Entwurf explizit wieder frei.
Unklare Zustellungen werden mit derselben gespeicherten Anfrage abgeglichen.
Beim OAuth-Abschluss speichert der Desktop nur die Versuch-ID, nicht den
Bestätigungscode. Nach einem Verbindungsabbruch fragt er die ursprüngliche
Factory nach dem Ergebnis dieses Versuchs, ohne den Abschluss erneut zu senden.
Bei einem Release-Abbruch prüfen Desktop und Android zuerst den exakten Lauf.
Technische Fehler bleiben im Log. Lokale Git-Helfer ohne belastbaren Beleg
werden nicht erneut gestartet; der Desktop nennt die zu prüfende Git-Referenz.

Mehrteilige **Projekteinstellungen** werden in der gespeicherten Reihenfolge
fortgesetzt, auch nach dem Schließen der Einstellungen oder einem Desktop-Neustart.
Der Desktop gleicht einen offenen Schritt nur mit derselben Factory und der
ursprünglichen Anfrage ab. Bei einer Ablehnung nennt er die betroffene Einstellung;
nicht gespeicherte Änderungen bleiben für die Bearbeitung erhalten.

Rechts über der Aufgabenliste stehen die Tabs **Queue (Zahl)**, **Draft (Zahl)** und
**Archiv (Zahl)**. Standard ist Queue; die Auswahl hat einen Akzent-Unterstrich.
Die Zahlen zählen alle Aufgaben des gewählten Projekts unabhängig vom Suchtext.
Die bisherige Gesamtzahl am Titel und das Filter-Pulldown entfallen.
Ins Archiv wechseln Aufgaben mit bestätigt erfolgreicher Ausführung und ohne
offene, abgelehnte oder ungeklärt zugestellte Gegenfrage. Fehler, Unterbrechungen,
wartende Arbeit und reine Vorbereitung bleiben aktuell; Entwürfe stehen separat.
Das Archiv ist eine automatische, schreibgeschützte Gruppierung: Daten und
Factory-Abläufe bleiben unverändert.

**+ Aufgabe** öffnet einen Dialog mit Prompt, Zuordnung und Anhängen:

Das Eingabefeld ist wie ein OpenCode-Prompt gestaltet: Monospace, dezente Fläche,
linke blaue Akzentlinie und ausgegrauter Platzhalter, ohne Projekt-/Längenanzeige.
Die Anhänge stehen über dem Textfeld. Bilder und Dateien lassen sich per Drag-and-drop
anpinnen; sie erscheinen als kompakte Vorschauen
nebeneinander mit einem Entfernen-X oben rechts. Textdateien zeigen einen
kleinen Textausschnitt statt einer Grafik, andere Dateien ein Dateisymbol.
Dateiname, Typ und Größe stehen im Hover-Tooltip. HTML/SVG-Code wird nur als
Text angezeigt, niemals ausgeführt oder mit externen Ressourcen nachgeladen.
Der Dialog wächst mit dem Inhalt bis zum verfügbaren Platz; erst dann scrollt
der Inhalt. Unter der Trennlinie steht standardmäßig nur die Aktionszeile.
Ein kleiner Phosphor-Reglerbutton links blendet die erweiterten Optionen samt
zweiter Trennlinie ein und aus, ohne ausgewählte Werte zu verwerfen.
Die erweiterte Zeile enthält die breite
Modellauswahl (etwa **Default (gpt-6.2-sol / OpenAI Arbeit)**), die Zuordnung mit
**Auto Runner** oder einem namentlich gewählten Runner, die Datei-Auswahl und
**MCPs**. In Android steht die Runner-Auswahl im Menü **Erweitert**. Die Auswahl
bleibt im Entwurf gespeichert. Jeder neue Intent startet mit **Auto Runner**;
bei einer festen Auswahl wartet der Intent auf diesen Runner und einen
verfügbaren Projektstand, statt auf einen anderen Runner auszuweichen.
Modellnamen stehen als
**Modell / Provider**. Eine weitere Trennlinie grenzt die Aktionszeile ab.
Sie enthält rechtsbündig genau einen Button mit fester Breite (200 pt);
direkt links daneben stehen mit 24 pt Abstand zwischen den Bedienelementen
**Nicht schließen** und **Entwurf**. Beide Checkboxen behalten ihren Zustand
auch nach einem Neustart. Der Button heißt entsprechend **Einreihen**,
**Einreihen & neu**, **Entwurf** oder **Entwurf & neu**.
Entwürfe starten keine Arbeit. Mit **Nicht schließen** öffnet sich nach
Bestätigung eine leere Aufgabe im selben Projekt; sonst schließt der Dialog.
Offline sind **Entwurf** und **MCPs** ausgeblendet. **Nicht schließen** bleibt:
Der einzelne Button heißt **Lokal vorbereiten** oder **Vorbereiten & neu**.
Die Bestätigung erscheint als Toast.
Icon-Aktionen haben deutsche Tooltips.
**Strg+V** übernimmt Screenshots aus der nativen
Zwischenablage als Bildanhang. Bei reinem Text fügt **Strg+V** den Text wie gewohnt
ein; **Strg+Umschalt+V** fügt nur Text ein.
Strg+C kopiert markierten Prompttext in die Systemzwischenablage. Unter Wayland
wird er bei vorhandenem Data-Control-Protokoll über eine eigene Verbindung
ausgeliefert, unabhängig vom Rendern oder Fokus des Fensters; andernfalls über
SDL. Leere Kopierausgaben löschen die vorhandene Zwischenablage nicht und
Kopierfehler erscheinen als Meldung.
Die Zuordnung blendet geschlossene und beendete Sessions aus. Wird eine bereits
gewählte Session geschlossen, muss die Zuordnung bewusst korrigiert werden;
der Entwurf wird nicht stillschweigend einer anderen Session zugeordnet.
Im geöffneten Menü stehen die vollständigen Sessiontitel in normaler Schriftgröße.
Lange Titel brechen um, einzeilige Optionen sind vertikal zentriert. Der Status
erscheint separat als farbige Pill.

Sessionnamen in Zuordnung, Sessionliste und Tabs verwenden den von OpenCode
gelieferten Titel. Der Runner überträgt ihn mit dem vorhandenen Leseauszug,
der Server liefert ihn als kleine Snapshot-Metadaten. Neue Sessions erhalten
keinen erzwungenen technischen Factory-Titel mehr. Bis ein brauchbarer Titel
vorliegt, wird das Arbeitsziel angezeigt. Bestehende manuelle OpenCode-Titel
werden nicht überschrieben; es gibt keinen zusätzlichen Modellaufruf zum Benennen.
Für die Titelübertragung sind aktualisierte Server und Runner erforderlich;
der reine Dialogumbau benötigt nur einen GUI-Neustart. Keine Schema-Migration nötig.

Beim Ziehen aus einem Dateimanager (z. B. Thunar) zeigt das Fenster eine blaue
Drop-Markierung. Loslassen bei geöffnetem Aufgabendialog lädt die Anhänge in
den lokalen Entwurf. SDL3 liefert Drag-Eintritt, Abbruch und Datei-Drops auch
unter nativem Wayland. Bei gesetztem `WAYLAND_DISPLAY` verwendet die GUI direkt
Wayland, ohne auf XWayland auszuweichen. Unter einer X11-Sitzung bleibt X11 nutzbar.
Die gebündelten SDL-Quellen erhalten eine gezielte Korrektur der Wayland-
Formatauswahl: Bei gleichzeitigen Datei- und Klartextangeboten haben Dateipfade
Vorrang. Details und festgelegte Quellversion: `vendor/sdl3-sys/YOLOFORGE-PATCH.md`.

- **Entwurf auf Server speichern** startet keine Arbeit.
- **Einreihen** gibt die Aufgabe ausdrücklich zur Bearbeitung frei.
- Im Prompt löst Enter die aktuelle Hauptaktion aus, Shift+Enter fügt eine
  neue Zeile ein. Strg+V hängt kopierte Dateien an und setzt den Fokus zurück
  in den Prompt. Das gilt auch für den Prompt in der OpenCode-Ansicht.
- Direkt in der OpenCode-Ansicht gesendete Prompts erscheinen sofort im Verlauf
  derselben Session. Der linke Balken bleibt grau, bis die Nachricht im
  OpenCode-Verlauf auftaucht. Dann wird er blau. Scheitert die Zustellung,
  bleibt der Prompt mit rotem Balken sichtbar. Separate Statusmeldungen entfallen.
- Während einer laufenden Antwort reiht **Senden** einen Folgeprompt normalerweise
  ein. Der Link **Jetzt senden** unten rechts am eingereihten Prompt stellt ihn
  auf OpenCode-Steering um: OpenCode kann ihn im laufenden Turn berücksichtigen,
  ohne den Turn abzubrechen. Andere Prompts bleiben normal eingereiht.
- Automatische Verteilung oder eine konkrete bestehende Arbeitssession auswählen.
- Bilder und Dateien über die Büroklammer neben „Senden“ oder per Drag-and-drop
  hinzufügen; Bilder auch aus der Zwischenablage. Das gilt auch für Folgeprompts
  in „Warten auf Abnahme“. Anhänge können vor dem Senden entfernt werden.
- Grenzen: vier Bilder mit zusammen 4 MiB sowie 16 weitere Dateien mit zusammen
  4 MiB. Factory hat keine separate Längenbegrenzung für den Prompt und kürzt ihn
  nicht. Die Größenlimits für HTTP-Anfragen und das Kontextlimit des Modells gelten weiterhin.
- Vorschauen dekodieren im Hintergrund mit Größen-/Speichergrenzen. Die Anzeige
  ist eine skalierte Vorschau, kein Ersatz für die unveränderten Originalbytes.

Die Liste zeigt Prompt-Auszüge, Bilder, Status und direkte Sprünge. Die
Detailansicht enthält vollständigen Auftrag, Anhänge, Routing, Ausführung,
Ergebnis und technische Metadaten. Bereits eingeplante Aufgaben werden nicht
nachträglich zu anderen Agentenprompts umgeschrieben; dafür Folgeaufgaben verwenden.

Eine deaktivierte Verteilung wird durch neue GUI-Aufgaben nicht unbemerkt wieder
aktiviert. Der alte CLI-Aufruf `SaveTask` behält seine bisherige Freigabesemantik.
Alte Clients können neue Datei-Anhänge nicht bearbeiten oder stillschweigend entfernen.

### Fragen

Suche links und die Tabs **Aktuell (Zahl)** / **Archiv (Zahl)** rechts stehen in
derselben Leiste wie bei Aufgaben. Aktuell ist der Standard. Nur bestätigte
Antworten sind archiviert; offene, abgelehnte, eingereihte und ungeklärt
zugestellte Antworten bleiben aktuell. Die Zähler zählen die Fragegruppen pro
Tab im gewählten Projekt unabhängig von der Suche. Die frühere Checkbox entfällt.

Eine Karte bündelt alle offenen und beantworteten Fragen eines ausgeführten
Auftrags. Gemischte Gruppen bleiben unter Aktuell und wandern erst bei vollständig
bestätigter Beantwortung ins Archiv. Oben links steht **Fragen zu: Aufgabentext**,
einzeilig mit Ellipse; rechts oben **Beantwortet**, **Teilweise beantwortet** oder
**Unbeantwortet**. Die zweite Zeile nennt die Anzahl offener und beantworteter
Teilfragen. Konkrete Fragen werden nur im Dialog gezeigt, die Aktionen stehen
rechts unten. Im gemeinsamen Dialog stehen
Formularfelder, Auswahloptionen, Beschreibungen und Berechtigungen. Antworten
werden vorab validiert und anschließend je Frage zugestellt. Das ist keine
atomare externe Sammelantwort: Bestätigung, Fehler und Zustellung bleiben pro
Teilfrage sichtbar. Bereits bestätigte Antworten werden nicht erneut abgeschickt.
Für native OpenCode-Rückfragen lassen sich über die Büroklammer bis zu vier
Bilder (insgesamt 4 MiB) auswählen und einzeln entfernen. Ein kompatibler Runner
stellt sie zuerst als Nachricht in dieselbe Session ein und sendet anschließend
die Antwort unverändert über das native Formular.

Bei geänderter Frage lassen sich der aktuelle Stand und die erhaltenen eigenen
Eingaben ausdrücklich prüfen. Frage- und Aufgabenentwürfe werden privat lokal
gespeichert. Markieren einer Benachrichtigung als gelesen beantwortet keine Frage.

### Sessions und OpenCode

Die gleiche Such-/Tab-Leiste bietet **Offen (Zahl)** / **Geschlossen (Zahl)**,
standardmäßig Offen. Explizit geschlossene Sessions und bestätigte
Runtime-Beendigungen stehen unter Geschlossen. Ein erfolgreicher Auftrag allein
schließt keine wiederverwendbare Session; unbestätigte Beendigungen bleiben
unter Offen sichtbar. Zähler gelten für das Projekt, unabhängig von der Suche.

Die Sessionzeilen nutzen dieselbe flache, rahmenlose Fläche wie Aufgaben:
oben den OpenCode-Titel, darunter „Letzte Aufgabe“ und „Zuletzt aktiv“.
Rechts oben zeigt eine Pill **Geschlossen**, **Offen** oder **Working**;
rechts unten stehen das Phosphor-„…“-Menü und **OpenCode anzeigen**.
Verwaltung, Fragenlinks und technische Metadaten liegen im Menü statt im Lesefluss.
Die letzte Aktivität basiert auf dauerhaften Ausführungs-/Frageänderungen und
zugeordneten Aufgaben, nicht auf Heartbeats oder dem Zeitpunkt des GUI-Abgleichs.
Ältere Server liefern nur die im Snapshot bereits bekannten Aufgaben-/Erstellungszeiten.
Geschlossene oder beendete Sessions werden nicht als verfügbare Ziele neuer
Aufgaben angeboten.

Der Verlauf im OpenCode-Tab ist **schreibgeschützt**:

Die Darstellung folgt der OpenCode-CLI: durchgehender Monospace-Verlauf über die
verfügbare Breite, Markdown mit Hervorhebungen und Syntaxfarben in Codeblöcken,
Nutzernachrichten mit linker Akzentlinie sowie kompakte Toolzeilen mit echtem
Toolnamen und Status. Überlegungen lassen sich aufklappen; Toolblöcke sind immer
offen und beginnen mit `$` statt eines Klapppfeils.
Toolblöcke liegen auf einer dezent grauen Fläche; Aufruf und Ausgabe erscheinen
in Grautönen, ohne Originaldaten-/Menüaktionen. Toolblöcke haben oben/unten
jeweils eine hinterlegte Leerzeile in Monospace-Zeilenhöhe. Ihre linke Kante und
Breite stimmen mit Eingabeblöcken überein. Patches zeigen Zeilennummern,
Syntaxfarben für Code und markierte hinzugefügte/entfernte Zeilen; bei Textdateien
bleibt der Text schlicht, die Änderungsmarkierung bleibt erhalten.
Die Textzeilen haben keinen
zusätzlichen vertikalen Widgetabstand und Nachrichten keine vertikalen Polster:
Zwischen Nachrichten steht genau eine echte Leerzeile. Bei Eingaben liegen oben
und unten je eine hinterlegte Leerzeile; Hintergrund und 6 pt breite blaue Linie
haben exakt dieselben Kanten. Eingaben haben kein Nachrichtenmenü. Fußzeilen mit Agent,
Modell, Zeit und Tokenzahlen entfallen vollständig. Das Menü **Ansicht und Archiv**
entfällt aus der OpenCode-Ansicht. Der Titel bleibt einzeilig mit Ellipse und
vollständigem Tooltip. Vollständiger Archivexport bleibt über das Session-Menü
in der Verwaltung erreichbar. Es wird kein Terminalhintergrund kopiert.

- Nachrichten und vollständige verfügbare Tooldaten aus dem dauerhaften Archiv.
- Automatisches Nachladen und optionales Folgen neuer Ausgaben.
- Zuerst der aktuelle Archivstand, nicht ein minutenlanger Durchlauf ab Nachricht 1.
  Der normale Lesemodus lädt dabei unterschiedliche Nachrichten mit ihrer jeweils
  neuesten Version, statt 32 Zwischenrevisionen desselben Toolaufrufs.
  Ältere Nachrichten werden beim Hochscrollen automatisch nachgeladen.
- Standardmäßig neueste Nachrichtenversion; alle archivierten Revisionen zuschaltbar.
- Aufgaben und Sessionverläufe werden mit variablen Zeilenhöhen virtualisiert;
  große Listen müssen nicht pro Frame vollständig gerendert werden.
- Gemeinsame Historie von Folgeausführungen wird nicht als doppelte Unterhaltung gezeigt.
- Zeit der Quellerfassung, laufende Synchronisierung und fehlende Inhalte sichtbar.
- Sehr lange Texte in verlustfreien, Unicode-sicheren Abschnitten statt stiller Kürzung.
- Vollständiger JSONL-Export unabhängig vom bereits im Fenster geladenen Verlauf.
- Inline-Anhänge und SHA256-geprüfter Export separat gesicherter Archivdateien.

Unter dem Verlauf offener und normal geschlossener Arbeitssessions steht derselbe Prompt-Editor wie bei
**Aufgabe hinzufügen**, einschließlich Bilder-/Datei-Drop, Anhangvorschauen und
Bild-Zwischenablage. **Prompten** erstellt eine dauerhafte Hintergrundaufgabe,
die fest an diese Session gebunden ist. Die Nutzerentscheidung ersetzt die
Orchestrator-Zuweisung; Runner, Modell und MCPs stammen aus der Session und
werden nicht erneut ausgewählt. Laufende Arbeit wird nicht unterbrochen:
Folgeaufgaben warten auf den sicheren Fortsetzungspunkt einschließlich
Archivbestätigung. Bestehende Pausen, Freigaben und Sicherheitsprüfungen gelten
weiterhin. Bei einer normal geschlossenen Session reaktiviert die erfolgreiche
Prompt-Annahme dieselbe Session zusammen mit der neuen Folgeaufgabe in einer
Transaktion. Ungültige Prompts oder die Wiederholung alter Anfragen reaktivieren
nichts. Ausdrücklich beendete Laufzeiten und Controller-Auswertungen haben keinen Editor.

Entwürfe bleiben pro Factory und Session erhalten, auch bei Tabwechsel oder
Neustart. Der Editor leert sich erst nach eindeutiger Serverbestätigung; bei
unklarer Zustellung wird dieselbe gespeicherte Anfrage geprüft statt eine zweite
Aufgabe anzulegen. Endpunkt: `POST /v1/commands/{root}/prompt`.

Die Ansicht ist Runner-/Factory-synchronisiert, **kein direktes Token-Streaming**.
Bereits verlorene, nie erfasste Inhalte kann die GUI nicht rekonstruieren.
Interrupt-Schaltflächen oder direkte Agentsteuerung gibt es im OpenCode-Tab nicht.

### Orchestrator, Runner und Diagnose

Orchestrator und Supervisor haben getrennte Sessionlisten mit Aktiv-/Verlauf-Tabs.
Verteilung, Sessionlimit und Supervisor-Konfiguration samt Historie liegen in den
erweiterten Projekteinstellungen.
Neue Verteilung und bereits laufende Prozesse werden bei Pause nicht gleichgesetzt.

Runner erscheinen in gleich breiten flachen Zeilen wie Aufgaben und Sessions:
Name links, farbige Verbindungspille rechts oben, darunter Standort, offene
Aufträge, letzter Kontakt und ein lesbarer OpenCode-Servicestatus. Laufende
Agentaufträge lassen sich über **OpenCode anzeigen** öffnen. Rohmetadaten,
technische IDs und der SSH-Konfigurationsbutton entfallen aus dieser Liste.
Im Normalbetrieb verbindet sich der Runner zur Factory-API und holt dort seine
Aufträge; weder die GUI noch der Server benötigen dafür SSH zum Runner.
SSH-Profile sind ausschließlich optionale Direktzugänge für native Terminals
oder spezielle Host-Helfer, keine Voraussetzung für die Runner-Steuerung.

Grüne Sidebar-Zahlen basieren auf frischen, vom Runner geprüften OpenCode-Services,
nicht auf alten `accepted`-Aufträgen. Services werden runnerbezogen dedupliziert;
mehrere Sessions können denselben Service nutzen. Nach 30 Sekunden ohne frischen
Nachweis oder bei gestörtem Runner verschwindet der grüne Präsenznachweis. Nach
Serverneustart wird keine persistierte Vermutung als Live-Präsenz wiederhergestellt.

Diagnose zeigt aktuelle Ereignisse automatisch und lädt ältere Historie separat
nach. Projekt-/Textfilter und vollständige Ereignisdaten bleiben verfügbar.
Die Liste verwendet dieselben flachen, gleich breiten Zeilen wie Aufgaben:
Ereignistitel links, Kategorie-Pill rechts oben, Zeitpunkt und Bezug darunter,
**Anzeigen** rechts unten. Die Ereignisdaten öffnen in einem separaten
Detailfenster; das vollständige Original wird über das Drei-Punkte-Menü geladen.

Verwaltungsdialoge decken Profile, Harness-JSON, Scheduler, Tickets/Abhängigkeiten,
Workstreams, Pause/Resume, vorhandene Container-Steuerungswiederholung,
Sessionabschluss, Compaction, Checkpoints, Reviews, Integration, Übergabe, Wissen,
Budgets und Gerätezugang ab. Technische Spezialfelder bleiben als strukturierte
Felder bzw. JSON zugänglich, nicht als Terminal-Ersatz.

Nichtinteraktive Readiness-, Fetch- und Hosting-Helfer laufen bei Bedarf lokal
oder über ein ausdrücklich gewähltes SSH-Profil. Kein stiller Wechsel von SSH zu lokal und keine
Weitergabe von OpenCode-Passwörtern an die GUI. Native Provider-/MCP-Anmeldung
und externe Browserformulare bleiben auf dem jeweiligen OpenCode-Host nötig;
die GUI behauptet keine erfolgreiche Anmeldung, bevor der Readiness-Stand dies zeigt.

### Benachrichtigungen

Die globale Schaltfläche zeigt ungelesene Meldungen und offene Fragegruppen
aller Projekte. Jede Meldung zeigt Projekt und Zeitpunkt auf zwei Zeilen.
Die Zielaktion benennt ihr Ziel, etwa **Zur Aufgabe** für den normalen
Aufgabendialog. Der Haken und das Öffnen des Ziels markieren die Meldung direkt
als gelesen. Lesestatus gilt je Geräteidentität; der Bootstrap-Zugang hat einen
gemeinsamen Lesestatus.

Ein eigener Einstellungsbereich für Desktop-Meldungen wird nicht mehr angeboten.
Die vorhandene ntfy-Outbox bleibt ein separater optionaler Hintergrundkanal.

## Verbindung und unklare Zustellung

Snapshot, SSE und regelmäßiger Abgleich halten die Ansichten aktuell. Dabei
werden binäre Anhangdaten nicht bei jedem Live-Abgleich erneut übertragen:
Desktop-Snapshot und SSE verwenden Metadaten, Originalanhänge werden bei Bedarf
separat geladen. In Diagnoseereignissen ist die ausgelagerte Nutzlast markiert;
das vollständige Originalereignis bleibt abrufbar. Bei Ausfall
wechselt die Oberfläche automatisch in den reduzierten Offline-Modus.
Server-Schreibaktionen sind dann gesperrt. Die App verbindet automatisch neu.

### Aufgaben offline vorbereiten

Ohne Serververbindung bleibt nur **Aufgaben**, **+ Aufgabe** und die gespeicherte
Projektauswahl aktiv. Alle anderen Menüpunkte, das Projektmenü, Session-Tabs und
die Factory-Einstellungen sind ausgegraut. Beim Verbindungsabbruch wird eine
andere Ansicht verlassen; offene Eingaben bleiben gespeichert. Die Verbindung
kann weiterhin über die Verbindungsübersicht im Footer eingerichtet werden.
Mittig unten steht orange:
**Offline-Modus: Aufgaben können nur lokal vorbereitet werden.**

Die reduzierte Liste zeigt lokal vorbereitete Aufgaben des gewählten Projekts.
Text und Anhänge werden dauerhaft lokal gespeichert; Aufgaben lassen sich
bearbeiten oder nach Bestätigung entfernen. Ohne zuvor gespeicherte Projekte
muss zunächst einmal eine Verbindung hergestellt werden.

Nach Wiederverbindung werden vorbereitete Aufgaben automatisch ausschließlich
an ihre ursprüngliche Factory und ihr ursprüngliches Projekt als **Server-Entwürfe**
übertragen. Sie starten keine Ausführung; die Freigabe erfolgt anschließend
explizit über **Einreihen**. Bei unklarer Zustellung wird dieselbe gespeicherte
Anfrage abgeglichen, nicht eine zweite Aufgabe erzeugt. Erst nach bestätigter
Übertragung verschwindet die lokale Kopie. Fehlende Projekte oder abgelehnte
Übertragungen lassen die Aufgabe lokal erhalten; technische Fehlerdetails stehen
in der Diagnose. Noch offene lokale Überarbeitungen werden erst nach erneutem
**Lokal vorbereiten** übertragen.

Schreibabsichten werden **vor HTTP** in einem privaten lokalen Journal gespeichert.
Bei einem Verbindungsabbruch bleiben Request-ID und Nutzlast unverändert.
Einmalige OAuth-Codes werden nicht gespeichert; hier genügt die Versuch-ID
für die reine Statusabfrage.
Desktop und Android gleichen gespeicherte Anfragen nach der Wiederverbindung
automatisch mit derselben Factory ab. Das Log enthält technische Details;
der Abgleich erfordert keinen manuellen Schritt im Log.
Einladungserstellung ist davon ausgenommen: ihr API fehlt eine idempotente
Request-ID, deshalb wird ein unklarer Aufruf nicht einfach wiederholt.

Revisionkonflikte bewahren Eingaben. Vergleich und Übernahme der aktuellen
Revision erfolgen ausdrücklich im Dialog, nicht durch blindes Überschreiben.
Gespeicherte Verwaltungsdialog-Entwürfe sind über Desktop-Einstellungen wieder
zugänglich. Einstellungen/Entwürfe liegen privat unter
`$XDG_DATA_HOME/yoloforge/desktop.json` (Dateimodus 0600, Verzeichnis 0700).

## Server-/Runner-Update und Linux-Paket

Server-Schema 32 ergänzt Benachrichtigungen und Lesebelege; Schema 33 ergänzt
persistente Aufgaben-Bearbeitungsreservierungen. Vor einem Serverupdate wie
üblich sichern; ältere Serverbinaries können Schema 33 nicht öffnen.
Server und Runner für Dateiaufgaben gemeinsam aktualisieren. Die GUI fällt bei
fehlenden neuen Endpunkten nicht unbemerkt auf sofortige Aufgabenfreigabe oder
geschätzte Instanzzahlen zurück.

GUI-Releasepakete enthalten GUI, Server, Runner, Desktop-Eintrag und Icon. Das
Paket in ein Benutzerverzeichnis entpacken und dieses Verzeichnis zum `PATH`
hinzufügen. `yoloforge.desktop` kann nach `~/.local/share/applications/`, das SVG
nach `~/.local/share/icons/hicolor/scalable/apps/yoloforge.svg` kopiert werden.
Die drei Binaries müssen für lokale Starts zusammenbleiben.

Linux benötigt eine X11- oder Wayland-Desktopumgebung und einen funktionierenden
OpenGL-3.3/EGL-Treiber. SDL3 wird aus fest versionierten Quellen statisch mitgebaut;
eine systemweit installierte SDL3-Bibliothek ist nicht nötig. Für den Build nutzt
CI CMake, Wayland-Protokolle und die Entwicklungsdateien für xkbcommon, Wayland,
X11 und OpenGL/EGL (Paketliste in `.github/workflows/ci.yml`). Light Theme und Windows-/macOS-Auslieferung
gehören nicht zu dieser Version.

## Entwicklungsprüfungen

### Gezielte GUI-Tests unter Windows

Bei tief verschachtelten Runner-Verzeichnissen überschreiten Cargo-Artefakte
und Rust-Sysroot-Dateien die Pfadgrenze von MSVC `link.exe` (`LNK1104` bzw.
`LNK1181`). Ein `\\?\`-Präfix oder nur ein kürzeres `CARGO_TARGET_DIR` reicht
nicht: native C-Abhängigkeiten müssen auch ihre Includes öffnen können.

Mit installiertem x64 Visual Studio C++ Build Tools und Windows SDK:

```powershell
powershell.exe -NoProfile -File scripts/test-gui-windows.ps1 `
  -TestFilter releases::tests::new_release_stays_visible_when_runner_is_temporarily_unavailable
```

Der Helfer lädt die MSVC-Umgebung, verwendet temporäre Laufwerkspfade für
Worktree, bestehenden Cargo-Cache, Cargo-Home und Rust-Sysroot und wählt Rusts
mitgelieferten LLVM-Linker. Für SDL verwendet er vorhandenes Ninja, sonst
NMake; ein explizites `CMAKE_GENERATOR` bleibt erhalten. Er benötigt keine
8.3-Dateinamen und verschiebt oder löscht keine Dateien.
Laufwerkszuordnungen und Prozessumgebung werden im
`finally`-Block zurückgenommen; der Exitcode des Testlaufs bleibt erhalten.
Der angegebene egui-Test startet weder eine GUI noch Factory-Dienste oder eine
Datenbank. Andere GUI-Tests können über `-TestFilter` gezielt ausgewählt werden.

### Weitere Prüfungen

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --workspace --locked
python3 scripts/smoke-gui.py
# Optional: isolierte API-Fixtures plus Screenshot nur des eigenen nativen Fensters
python3 scripts/smoke-gui.py --screenshots /absoluter/neuer/ausgabepfad
# X11-Fallback in CI, ohne eine vorhandene Wayland-Sitzung anzusprechen:
# env -u WAYLAND_DISPLAY xvfb-run -a python3 scripts/smoke-gui.py --screenshots target/gui-smoke
# Natives Wayland + echte GTK-Datei-Drops, ohne Factory-Dienste:
# benötigt Sway, grim, wtype, C-Compiler, wayland-scanner und GTK3-PyGObject
python3 scripts/smoke-gui-wayland.py
python3 scripts/smoke-gui-wayland.py --uri-only
# Optional zusätzlich: echte Thunar-Instanz mit eigenem Test-DBus/Benutzerverzeichnis
python3 scripts/smoke-gui-wayland.py --thunar
python3 scripts/smoke-gui-wayland.py --covered-clipboard
```

Die Prüfungen starten einen eigenen kurzlebigen Server mit synthetischen
Runner-/Sessiondaten, keine Modelle und keine Produktionsaufträge. Vorhandene
Screenshot-Belege werden nicht überschrieben. Weitere Planung und Zuordnung:
[GUI-Plan](gui-plan.md), [Funktionsparität](gui-parity.md).
