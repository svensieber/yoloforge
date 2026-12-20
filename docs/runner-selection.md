# Automatische Runner-Auswahl für Intents

## Chat-Runner mit `--no-intents`

Ohne Zusatzparameter bleibt jeder Runner ein normaler Ausführungsrunner.
`factory-runner … --no-intents` meldet dagegen eine verbindliche Startregel:
Die Factory vergibt diesem Runner keine neuen Intent-, Review-, Integrations-,
Release- oder Integrationsprüfaufträge, auch nicht als Failover oder über direkte
API-Zuweisung. Chats, ihre bisherigen Tools und der Projekt-Sync bleiben aktiv.
Die Registrierung speichert die Regel dauerhaft; ein Factory-Neustart hebt sie
nicht auf. Erst eine neue Registrierung ohne den Schalter erlaubt neue Aufträge.

Bereits zugewiesene Intent-Arbeitsbereiche dürfen ihren Auftrag einschließlich
erforderlicher Folgeschritte fertigstellen. Neue Reviews wechseln auf einen
geeigneten Ausführungsrunner. Bereits laufende Reviews, Prüfungen und Releases
werden nicht abgebrochen. Ohne geeigneten Ausführungsrunner warten neue Intents
und starten später automatisch.

Chats auf diesem Runner erhalten den Hinweis, standardmäßig keine Builds oder
Tests auszuführen. Ein ausdrücklicher Nutzerauftrag darf das übersteuern; es
werden keine zusätzlichen Tools gesperrt. Gewünschte Änderungen an Validierungs-,
Build-, Test-, Release- und Deployment-Skripten sowie ihrer Konfiguration erledigt
der Chat direkt, ohne deswegen einen Intent vorzuschlagen. Release-Ausführung
und Deployment bleiben vom Bearbeiten ihrer Skripte getrennt.

`scripts/cleanup-deployment-cache.py` zeigt standardmäßig nur entbehrliche
Deployment-Caches an; `--apply` bereinigt sie. Aufbewahrung: mindestens sieben
Tage und die zwei neuesten Uploads/Downloads beziehungsweise Server-Images;
alle von Containern verwendeten Images bleiben erhalten. Ungenutzter Docker-
Build-Cache wird erst nach sieben Tagen und unter Beibehaltung von 2 GB
bereinigt. Arbeitsbereiche, Git-Historien, Datenbanken, Releases und Backups
werden nicht durchsucht oder gelöscht. Die Bereinigung gehört in einen
Hintergrund-Timer, niemals in einen Ansichts-Request.

Die Factory prüft zuerst, welche Runner für einen neuen Implementierlauf einen nutzbaren Projektstand und die benötigte Modellunterstützung haben. MCPs sind dafür keine Bedingung. Ein kompatibler schwächerer Runner kann übernehmen, wenn kein stärkerer kompatibler Runner bereit ist. Eine feste Intent-Zuordnung bleibt fest; laufende und bestehende native Sessions werden deswegen nicht verschoben.

Unter geeigneten Runnern gewinnt der kleinste projizierte Belegungsscore:
`(aktive Commands + 1) / Hardware-Slots × (1 + 0,5 × CPU-Last)`.
Die Hardware-Slots bleiben wie in PR #17 die gemeldete logische CPU-Anzahl,
begrenzt auf etwa eine CPU pro 2 GiB Gesamtspeicher (mindestens ein Speicher-Slot).
Als Belegung zählen ausstehende und angenommene Commands über **alle Projekte**;
Orchestrator- und Merger-Commands sind ausgenommen. Damit bleibt die Verteilung
auch bei Überbelegung proportional. Projektbezogene Parallelitätslimits gelten
unabhängig davon unverändert.

Die CPU-Last stammt ausschließlich aus `host_cpu_percent` der vorhandenen
Heartbeat-Telemetrie; es gibt keine zusätzlichen Maschinenabfragen. Sie wird als
Anteil von 0 bis 1 gewichtet und erhöht den Score somit um höchstens 50 Prozent.
So kann auch externe CPU-Last die Auswahl verändern, ohne Hardwarekapazität und
Command-Belegung zu verdrängen. Die Berechnung verwendet ganzzahlige
0,001-Prozentpunkte. Für die ersten 10 Sekunden ab dem serverseitigen
Messzeitpunkt gilt das volle Gewicht; danach sinkt es linear auf null bei
30 Sekunden. Das begrenzt den Einfluss von Lastspitzen und vermeidet einen
abrupten Ablauf aktueller Messwerte. Bereits gestartete Arbeit wird nicht
verschoben. Fehlende, ungültige, zukünftige oder mindestens 30 Sekunden alte
Messwerte tragen neutral bei; sie blockieren keine Zuweisung. Weitere Heartbeats
ohne neue Messung verlängern deren Gültigkeit nicht.

Bei gleichem Score entscheiden Hardware-Slots, Gesamtspeicher, CPU-Anzahl,
weniger Commands und schließlich die Runner-ID. Runner ohne Hardwaredaten
kommen weiterhin infrage, werden aber hinter Runnern mit bekannter Kapazität
eingeordnet. Die aktuelle RAM-Auslastung wird nicht bewertet.

Wenn ein Projekt optionale MCPs freigibt, prüft das Modell den Intent-Text im selben kurzen Aufruf, der auch den Titel erstellt. Es kann nur MCPs aus dieser Projektfreigabe auswählen; explizite Auswahlen und Pflicht-MCPs bleiben bestehen. Der Intent wartet nicht auf diese Antwort.

Unter den geeigneten Runnern mit freiem Hardware-Slot haben die Vorrang, auf denen die meisten **benötigten** lokalen MCPs aktiviert sind; unter ihnen entscheidet der Belegungsscore. Ein Runner ohne Hardwaredaten hat dabei keinen Vorrang. Benötigt sind die vom Modell ausgewählten. Solange dessen Antwort fehlt, zählen stattdessen die MCPs des Intents, deren Name oder ID im Intent-Text steht; für historische Pflicht-MCPs gilt das immer. MCPs, die ein Intent nur durch die Projektfreigabe hat, beeinflussen die Auswahl nicht. Ist zum Beispiel Blender nur auf einem Windows-Runner aktiviert, geht ein Intent, der Blender benötigt, dorthin, solange dort ein Slot frei ist. Sonst entscheidet allein der Belegungsscore, und der Intent startet ohne Blender; er wartet nie auf ein MCP.

## Projekt-Automation bleibt unabhängig

Integrator und neue Project-Engineer-Kontexte laufen auf dem Factory-Executor, unabhängig vom Intent-Parallelitätslimit. Die Integrator-Validierung wird von einem verbundenen Runner mit Validierungsunterstützung abgeholt: Ein lokaler Projekt-Checkout und freie Intent-Slots sind dafür nicht erforderlich. Der Runner lädt den unveränderlichen Kandidaten in einen temporären Checkout. Nach Verbindungsverlust läuft die 30-Sekunden-Lease ab; ein neuer Versuch mit neuer Lauf-ID kann von einem anderen Runner übernommen werden. Verspätete Ergebnisse des alten Versuchs können diesen nicht abschließen.

Isolierte Agent-Worktrees und ihre Vorbereitung warten nicht auf laufende Intents. Dieselbe Session, derselbe Worktree, überlappende Pfade und konkurrierende Ziel-Git-Operationen bleiben geschützt. Bei Projekten ohne Factory-Synchronisierung wird der aktive Quell-Runner auch ohne neue Intents geprüft und bei Ausfall durch einen geeigneten verbundenen Runner ersetzt.

Automatische rein lesende Auswertungen von Orchestrator, Supervisor und Memorizer werden nach Runner-Verbindungsverlust beendet und neu eingeplant. Das gilt nicht für Implementierungen, Reviews, manuelle Turns oder schreibende Engineer-/Integrator-Sessions; deren Arbeitsstände werden nicht blind wiederholt.
