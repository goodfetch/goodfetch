# Foxhound et Collie

**Proposition produit et architecture · 12 décembre 2026**  
Goodfetch `40b9b917b5` · Document de décision · Objectifs proposés, hors publication

## Réduire le coût de chaque résultat livré

Je recommande de garder **un seul moteur Foxhound** et de renforcer **Collie pour automatiser le navigateur** en autonomie ou dans un crawl. Dans les deux produits, chaque option coûteuse doit avoir un déclencheur explicite et un test qui vérifie qu’elle ne consomme rien une fois désactivée.

> **Ambition proposée**  
> Dépasser Spider sur chaque scénario commun à garanties égales. Pour Collie, obtenir le bon effet à chaque action, puis battre les outils de navigateur sur le temps et le coût de cet effet. Sur 10 000 pages, il faudrait multiplier le débit HTTP par sept pour dépasser de 5 % le repère historique de Spider.

### Les quatre décisions qui changent le produit

1. **Compter ce qui arrive au client.** Un article manquant, un clic sans effet ou un format erroné invalident le résultat demandé. Vérifier la dernière livraison et la comparer indépendamment à la demande.
2. **Rendre la lecture simple réellement légère.** Une seule analyse HTML. Construire uniquement les champs et liens demandés. Différer Markdown, rendu, fichiers, OCR, IA, index et rapports détaillés jusqu’à leur utilisation.
3. **Réduire le travail en série de Foxhound.** Garder un responsable unique de l’admission des URL et un seul thread d’écriture SQLite. Supprimer les calculs et lectures redondants, regrouper les écritures, puis augmenter le parallélisme dans des limites mesurées.
4. **Livrer des fonctions faciles à essayer.** Lire une URL, cartographier un site ou traiter une liste. Avec Collie, vérifier l’état final de chaque action. Proposer un reçu facultatif qui explique le résultat et sa reprise.

### Ce que je lancerais en premier

Un premier cycle de **cinq jours d’ingénierie** pour rendre les résultats fiables et isoler les coûts. Corriger la pagination et le clic instable, puis mesurer séparément l’analyse des liens, SQLite et les threads. À l’issue du cycle, retenir les gains démontrés et chiffrer le travail restant.

**Engagement proposé** · Viser la première place sur tout le périmètre commun, publier les défaites et les égalités, conserver les garanties de reprise, d’isolation et de respect des sites.

---

## Ce qu’il faut gagner sur Spider

Sur 10 000 pages, le coût CPU par page de Foxhound atteint **2,73 fois celui de Spider**. Foxhound utilise aussi moins de cœurs. Spider atteint **6,66 fois** le débit de Foxhound.

### Le renversement entre petits et grands sites

| Pages | Foxhound | Spider 2.53.9 | CPU Foxhound | CPU Spider |
|---:|---:|---:|---:|---:|
| 100 | 365 p/s | 235 p/s | 2,669 ms | 1,101 ms |
| 1 000 | 1 828 p/s | 7 636 p/s | 0,988 ms | 0,561 ms |
| 10 000 | 3 040 p/s | 20 251 p/s | 0,792 ms | 0,290 ms |

Médianes historiques HTTP brut, processus à froid, concurrence 16, profil optimisé à réglages rapprochés (`peak/matched`). CPU par page. Les 90 essais, tous profils confondus, déclarent le nombre attendu et zéro faux succès. La vérification agrégée ne prouve pas l’identité de chaque résultat.

### Budget de travail proposé pour 10 000 pages

> **21 264 pages utiles/s**  
> Une cible de conception à +5 % sur l’ancien repère de Spider, soit environ 470 ms pour le lot complet, contre 3 289 ms observées chez Foxhound. Ce seuil devra évoluer avec le concurrent et le protocole.

| Hypothèse de travail | Débit théorique | Enseignement |
|---|---:|---|
| 8 cœurs effectifs à 0,792 ms/page | ≈ 10 100 p/s | Les threads seuls ne suffisent pas. |
| 2,41 cœurs à 0,275 ms/page | ≈ 8 760 p/s | Le CPU seul ne suffit pas. |
| 6 cœurs à 0,275 ms/page | ≈ 21 818 p/s | Viser −65 % de CPU par page et plus de parallélisme. |

Un cœur effectif correspond à une seconde CPU par seconde écoulée. Le débit théorique vaut 1 000 × cœurs effectifs ÷ ms CPU par page. À la cible, toute étape obligatoire à un seul exécutant doit tenir sous **47 µs par page en moyenne**. Il faut garder une marge pour le démarrage, les attentes et la fermeture.

Le serveur de test devra lui aussi tenir cette cadence à la concurrence choisie. Le contrôle initial à 11 140 requêtes/s à concurrence 2 visait une charge de 1 000 requêtes/s.

**À retenir** · Ces calculs fixent un budget. Cinq blocs sur les sept requis pour cette série, une calibration insuffisante et des sorties inégalement observées empêchent de conclure. Spider 2.54.9 a été essayé fonctionnellement, sans nouvelle mesure de débit.

---

## Foxhound · Réduire le travail par page

Conserver le chemin commun d’admission, de politique, de collecte et de livraison. Chaque demande choisit ses lecteurs avant le premier octet. Un module désactivé ne crée aucun travail qui lui soit propre.

### 1 · Lire et préparer les liens une seule fois

Pour un crawl qui demande uniquement des liens, lire le flux HTML sans arbre complet, observateurs génériques, copies d’ancêtres ni objet de réponse jeté. Résoudre chaque lien répété une fois **à base et règles identiques**. Conserver l’ordre, chaque occurrence utile, les refus et les compteurs.

Sur le site de 10 000 pages étudié, 51 % des liens répètent une adresse de la même page. Ce chiffre donne le potentiel de réutilisation, sans prédire les gains CPU. Comparer les sorties à la lecture actuelle sur HTML mal formé, encodages, changement de base, redirections, liens tous distincts et lecteurs spéciaux.

### 2 · Regrouper les écritures sans perdre la reprise

Mesurer séparément attente des écritures, requêtes SQL, points de sauvegarde, octets du journal, validations et synchronisation finale. Réutiliser les résultats déjà calculés, regrouper les modifications compatibles et renvoyer les compteurs modifiés dans la même opération.

Conserver l’ordre, les contrôles de propriété de chaque tentative, l’annulation atomique et les barrières avant effet externe. Injecter une panne entre deux étapes. Le lecteur en direct et le consommateur après reprise doivent retrouver exactement les éléments promis.

> **Ma recommandation sur SQLite**  
> Conserver `run_state.durability=off` et ses garanties actuelles. L’arrêt propre termine le dernier lot et synchronise le journal. Préserver reprise après arrêt propre, SQL, lecture en direct, destinations et mémoire bornée. Aucun coût fixe de 150 à 400 ms à la fermeture n’a été isolé.

### 3 · Augmenter le parallélisme utile

Comparer 2, 4, 8 threads et un par cœur sur le même crawl HTTP. Mesurer attente des tâches, occupation, files et débit. Garder la lecture légère en ligne. Tester le transfert des calculs lourds au groupe de threads existant. Mesurer séparément le pilote et le binaire livré, qui dimensionnent différemment leurs tâches.

Réserver nombre d’éléments **et** octets avant de démarrer. Limiter corps décompressés, arbres et sorties, libérer les réservations à l’annulation. Retenir la configuration la plus sobre à débit équivalent, avec temps d’attente et équité par domaine préservées.

---

## Foxhound · Prouver la livraison

Un crawl peut respecter toutes ses règles et livrer zéro article. Donner au client le choix d’exiger un minimum de documents utiles ou une réponse valide pour chaque entrée. Le bilan du crawl conserve sa signification.

### Trois contrôles indépendants

| Contrôle | Constat reproductible | Modification et preuve attendue |
|---|---|---|
| Accès autorisé | Les cinq configurations ont trouvé les trois pages autorisées. Sur un nouveau site dont le fichier robots répond 503, seules Foxhound et Webclaw ont suspendu la visite initiale. | Vérifier les URL, leur multiplicité, les redirections et le motif des refus depuis le serveur témoin. Aucune visite interdite. |
| Document utile | Après un 429, Foxhound a marqué le document bloqué et terminé un crawl vérifié avec zéro article. Webclaw a récupéré seul le document. | Distinguer « bloqué » et « objectif atteint ». Autoriser sur demande une nouvelle lecture idempotente ciblée, après le délai commun du domaine, dans le budget restant. |
| Résultat reçu | L’adaptateur a annoncé 1 001 lectures réussies et renvoyé 1 000 articles. Le client n’a lu que la première page de résultats. | Suivre tous les curseurs. Comparer entrée, statut, contenu et empreinte à 999, 1 000 et 1 001. Remplacer un article par un doublon doit faire échouer le contrôle. |

**Délai et reprise** · Honorer `Retry-After` sans occuper un travailleur. Si le délai dépasse le budget, signaler le manque. Ne jamais relancer l’ensemble des blocages, une écriture ou un effet incertain pour remplir un quota.

### Deux risques à régler avant de promettre la fiabilité

- **Visibilité SQLite.** Un premier résultat de 19 654 octets restait invisible au seuil de 1 024 octets. Le seuil d’une page le rendait visible. Les deux résultats ont survécu à l’arrêt propre. Corriger la comptabilisation, isoler les seuils de temps, taille et nombre, puis couper le processus de part et d’autre de la validation.
- **Livraison distante.** Une file isolée a cessé d’avancer après un accusé sans crédit. Reproduire sur plusieurs processus, saturer la file, interrompre un lecteur et perdre un accusé. Rapprocher les identifiants jusqu’à destination. Aucune perte distribuée n’est démontrée.

> **Différenciation proposée**  
> Un reçu facultatif relie l’entrée, les règles appliquées, le mode de lecture, la source, l’empreinte, la reprise et la confirmation de destination. Un rejeu hors réseau vérifie le contenu archivé. Le reçu indique précisément ce que la destination a confirmé.

---

## Foxhound · La parité par usage

Les cinq installations ont réussi le petit crawl de référence. Les différences apparaissent quand le client demande une carte, une conversion précise, un flux complet ou un service persistant. Je livrerais ces fonctions dans cet ordre.

### Premier lot · Quatre opérations immédiatement utiles

| Demande | Point de départ | Contrat à livrer |
|---|---|---|
| Lire une URL | Firecrawl Local et Webclaw. Foxhound sait déjà extraire texte, liens et champs. | Un appel sur le crawl existant, sans suivi de liens. Renvoyer contenu, métadonnées et statut. Signaler le besoin de rendu si le contenu manque. |
| Convertir un fichier | Webclaw lit des octets en entrée. Le chemin direct de Foxhound reste à compléter. | Entrée standard ou octets vers le format demandé, sans réseau, navigateur ni fichier de crawl. Vérifier titres, tableaux, code et liens. |
| Cartographier un site | Sans sitemap, Firecrawl Local trouve quatre candidats et l’API auto-hébergée zéro. Foxhound expose les liens de départ. | Une carte bornée, avec origine, rang, statut et raison. Retrouver quatre candidats, en classer trois admissibles et éviter toute visite des pages listées. |
| Lire une liste | Lots Firecrawl, flux Webclaw, abonnements Spider. Foxhound possède déjà les résultats persistés et les curseurs. | Un résultat terminal par index, doublons et erreurs compris. Pagination complète, annulation et reprise au bon index, même avec un lecteur lent. |

### Deuxième lot · Rendre les résultats réutilisables

- **Documents.** Découper sous un budget de jetons, citer les passages exacts, lire PDF paginés, Office, CSV et XML. Activer explicitement les autres formats et l’OCR local. Borner décompression, temps et mémoire. Refuser les formats non pris en charge.
- **Suivi.** Comparer à une référence valide, programmer une occurrence dans le service local, vérifier le déclenchement après redémarrage. Envoyer la différence une fois selon la garantie de destination. Proposer miroir HTML et archive WARC avec rejeu.

### Troisième lot · Services et intégrations à la demande

Servir les mêmes options par SDK, CLI, MCP et HTTP. Ajouter la compatibilité Firecrawl par opération, avec erreur explicite pour toute option absente. Isoler recherche web, extraction par schéma, recherche multisource et connecteurs spécialisés. Valider chaque source, signaler ses contradictions et mesurer le coût du fournisseur.

---

## Collie · Un geste fiable et vérifiable

Collie doit pouvoir tenir seul face à Playwright et Puppeteer. Sa valeur supplémentaire serait de relier une action à un effet vérifiable, y compris après une interruption. Foxhound réutiliserait ces mêmes garanties pour les pages dynamiques.

> **Le score de 18/19 masque deux résultats différents**  
> Avec la protection active, Collie a annoncé à tort un succès sur la cible mobile dans 15 essais sur 15. Playwright a échoué sur un doublon temporaire dans ses dix essais protégés, sans annoncer de succès. Le premier défaut à éliminer est le faux succès.

### Ce que je changerais dans le contrôle avant action

| Situation | Comportement demandé | Preuve indépendante |
|---|---|---|
| Cible en mouvement · /5 | Comparer la géométrie du même élément sur deux images consécutives, même sans animation CSS. Revalider la cible au geste. | Un clic reçu après stabilisation. En cas de dépassement du délai, aucun clic. |
| Deux cibles persistantes · /9 | Conserver l’attente d’unicité, y compris avec l’option explicite `force`. | Refus au délai. Aucune des deux cibles n’a reçu de clic. |
| Doublon transitoire · /27 | Laisser disparaître le doublon à 180 ms, puis vérifier la cible restante. | Un clic sur la bonne cible. Un refus immédiat casserait ce cas déjà réussi. |

**Critère de sortie** · 19 décisions correctes sur 19, zéro faux succès et zéro effet supplémentaire, sur chaque répétition protégée. Garder la vérification dans le navigateur et mesurer le coût en commandes et en temps. Réviser la règle de stabilité de l’ADR 0019.

### De la commande à l’effet observable

1. **Atteindre la parité d’usage.** Tester sélecteurs, attentes, saisie, clavier, onglets, fichiers, téléchargements et lecture multichamp. Compléter assertions, captures masquées, impression PDF et MHTML. Vérifier les octets et le contenu du fichier final.
2. **Prouver l’effet demandé.** Après une commande de test, vérifier sa référence dans la page et côté serveur. Si l’envoi est incertain, réconcilier le journal de l’effet déclaré avant toute reprise. Interdire un second envoi automatique.
3. **Ouvrir les intégrations.** Éprouver le prêt d’une page à un client tiers et l’emprunt d’un navigateur. Révoquer l’accès à la déconnexion, isoler les autres Sessions et conserver le navigateur du propriétaire.

---

## Accélérer le navigateur sans fuite d’état

Distinguer le temps d’un geste Collie du débit d’un crawl Foxhound qui utilise Collie. Le premier dépend notamment des vérifications et de la sauvegarde. Le second dépend aussi du nombre de navigateurs, de leur réutilisation et de la concurrence.

### Collie · Les trois expériences prioritaires

| Expérience | Pourquoi la faire | Condition d’adoption |
|---|---|---|
| Relais réseau authentifié | Écarts bruts de +981 et +798 ms. Les contenus différaient de 3 648 octets dans les deux cas. | À contenu identique, isoler `TCP_NODELAY` puis le regroupement des écritures déjà disponibles. Exiger un délai réduit sans dégrader flux, annulation ni contrôles. |
| État de la Session | Des gestes relisent cookies et stockage local. Compter lectures, octets et temps. | Regrouper les captures aux points où l’état devient observable conserve les modifications, suppressions, redémarrages et lectures explicites. |
| Commandes navigateur | Le registre compte 5 commandes par tentative de clic, 2 de saisie et 4 de touche. La moyenne du parcours entier les mélange. | Mesurer navigation, attente, geste et sauvegarde séparément. Éliminer les allers-retours inutiles à effet égal. Garder la lecture de plusieurs champs en une commande. |

### Foxhound · Le rendu de 1 000 pages

| Essai historique à 16 pages simultanées | Pages/s | CPU total | Pic mémoire relevé |
|---|---:|---:|---:|
| Foxhound avec Collie | 55,71 | 149,15 s | 4 764 Mio |
| Playwright | 88,74 | 54,57 s | 2 483 Mio |

Les configurations différaient par l’isolation, la durée de vie du navigateur et les contrôles. Cet écart oriente le travail. Il ne classe ni Collie seul ni Spider.

- **Seize identités isolées.** Comparer un puis deux processus Chrome, avec seize contextes distincts dans les deux cas. Échelonner les renouvellements au lieu de recycler ensemble. Vérifier l’absence de fuite entre deux comptes.
- **Une identité partagée intentionnellement.** Comparer séparément une Session et seize onglets sur un site sans état. Aligner version, lancement à froid, sandbox, cache et scénario. Compter les interceptions utiles, les redémarrages et l’effet JavaScript final.

**Règle constante** · Deux Sessions ne partagent jamais un contexte. Toute optimisation respecte cette frontière.

---

## Définir une victoire à travail égal

Geler le périmètre avant les mesures. L’adaptateur Spider historique déclare les quatre premières lignes. Les suivantes complètent la comparaison quand les deux côtés peuvent fournir le même résultat.

| Famille | Travail identique à imposer | Critère principal proposé |
|---|---|---|
| HTTP brut · `raw` | Même graphe, URL admises, dédoublonnage, sortie et lecture complète des résultats. | URL correctes par seconde, lancement et fermeture compris. |
| Cadence · `polite` | Mêmes règles robots, limites par site et délais. Vérifier les horodatages du serveur. | Coût par résultat à cadence imposée. Une égalité de débit reste une égalité. |
| Réseau · `realistic` | Même latence, origines, échecs, redirections, compression et reprises autorisées. | Pages utiles par seconde dans le délai. Publier aussi les p95 et p99. |
| Code client · `handled` | Appeler réellement le code SDK sur chaque page, extraire et remettre le même résultat. | Résultats confirmés par seconde, client compris. |
| Extraction et rendu | Même document, champs, formats et effets. Activer et vérifier le navigateur Spider s’il est disponible. | Documents conformes ou effets confirmés par seconde. |
| Grande échelle et reprise | 1 million puis 10 millions d’URL, distinctes puis répétées. Distinguer admission seule, crawl complet et reprise. | Pic mémoire à couverture égale pour l’échelle. Temps de récupération à perte égale pour la reprise. |

### La grille de comparaison

1. **Tailles et ressources.** 1, 100, 1 000 et 10 000 pages, puis grande échelle. Concurrence 1, 16 et jusqu’à saturation sous le même plafond. Un et plusieurs domaines. Sites avec beaucoup de liens uniques puis répétés. Réseau local et latences de 20 à 100 ms.
2. **Cycles de vie.** Mesurer séparément processus neuf, moteur réellement réutilisé, connexions chaudes et documents en cache. Un pilote persistant a créé quatre moteurs différents. Enregistrer les identités réelles et démontrer l’état du cache.
3. **Réglages et versions.** Publier les réglages livrés et ceux à garanties alignées, chaque différence déclarée. Même budget matériel. Comparer allocateurs et options de compilation symétriquement. Figer les versions stables à la date du test et préserver la série historique séparément.

Sur un essai isolé d’admission de 10 millions d’URL, Foxhound a culminé à 94,5 Mio, Spider à 37,7 Mio avec disque et 672,1 Mio sans disque. Les trois ont terminé. Répéter à charge contrôlée.

**Couverture obligatoire** · Une fonction absente, une garantie différente ou un test manquant restent visibles. Aucune de ces situations ne vaut une victoire.

---

## Le tableau de bord qui décide

Pour chaque configuration, compter les résultats attendus, reçus, absents, refusés et déclarés à tort réussis. Une source indépendante vérifie les identités, le contenu et l’effet. Le temps inclut la consommation de la dernière sortie et la fin du travail requis.

### Mesurer ensemble la vitesse et son prix

| Axe | Mesure exigée | Règle de lecture |
|---|---|---|
| Qualité | Résultats conformes, refus corrects, faux succès, actions supplémentaires, livraison finale. | Un faux succès ou une visite interdite exclut le succès du contrat. Le seuil global de faisabilité de 95 % ne suffit pas. |
| Temps | Débit utile, premier résultat, dernier accusé, fin réelle, latences p50, p95 et p99. | Tester aussi les arrivées à cadence fixe et la saturation. Afficher les délais dépassés. |
| Calcul et coût | CPU par résultat, mémoire intégrée en Go·s, octets réseau et disque, coût normalisé pour 1 000 résultats utiles. | Inclure client, moteurs, navigateurs, files et services nécessaires. Isoler les coûts fixes et les fournisseurs. |
| Mémoire | Pic de la somme des mémoires proportionnelles des processus, pic du groupe système et mémoire au repos séparés. | À 10 000 pages, les pics du groupe passent de 60 contre 118 Mio en profil optimisé à 60,5 contre 37,6 en profil de base, Foxhound puis Spider. L’avantage change de camp. |

### La règle de preuve

- **Préparer.** Exiger binaires vérifiés, contrôle T3 vert sur la version testée et hôte réservé. Prouver que le serveur témoin dépasse le débit visé. Comparer chaque outil à lui-même pour calibrer le bruit. Fixer un critère principal par famille, les marges et le nombre de comparaisons avant la campagne.
- **Répéter.** Alterner aléatoirement les deux outils en blocs appariés. Viser au moins 12 blocs pour 100 comparaisons au plus, davantage si la calibration l’impose. Employer le test de permutation apparié et la correction de Holm. Garder les échecs au classement et publier leur fréquence.
- **Trancher.** Appliquer l’ADR 0025, avec intervalles à 95 % pour la supériorité et 90 % pour l’équivalence. Marge pratique de 5 % pour débit utile, pic de mémoire proportionnelle et coût. Une médiane au-dessus de la cible reste insuffisante.

> **Convention de communication**  
> « Plus rapide partout » exige la supériorité du débit ou de la latence sur chaque cas annoncé. « Meilleur sur tous les axes » exige en plus un avantage démontré sur chaque ressource annoncée, à qualité au moins égale. Une égalité, une défaite ou une incertitude suffit à écarter la formule générale.

---

## Le vrai coût des options désactivées

Chaque fonction supplémentaire doit déclarer comment elle s’active, ce que le client reçoit, et ce qui disparaît quand elle est désactivée. Le contrôle porte sur le travail ajouté par la fonction, en gardant les garanties communes.

| Fonction | Déclencheur proposé | Preuve exigée quand elle est inactive |
|---|---|---|
| Rendu et analyse de page | Rendu demandé, recours autorisé au navigateur ou lecteur structurel. | Aucun lancement ni arbre pour une conversion statique simple. Sur réseau, tracer séparément la politique de consentement. |
| Formats et preuves | Champs, Markdown, découpage, citations, capture, archive ou reçu demandés. | Aucune conversion, copie de pièce jointe, capture, création d’index ou écriture propre au format. |
| Analyse de fichiers et IA | Type de fichier autorisé, OCR local activé, ou fournisseur choisi avec une limite de coût. | Aucun chargement de modèle, appel réseau, lecture supplémentaire du corps ou processus du module. |
| Suivi et livraison | Planification, notification, destination ou flux explicitement choisi. | Aucun réveil de minuterie, abonnement, calcul de différence ou file pour une destination inutilisée. |
| Distribution | Demande explicite de travailleurs distants. | Aucun pair recherché, serveur auxiliaire lancé ou lot sérialisé pour le réseau. |

### Les limites à respecter

- **HTTP.** Le mode automatique peut échantillonner les trois premières requêtes par catégorie et domaine. Même en HTTP forcé, le consentement peut provoquer une sonde navigateur. Le mode statique strict proposé doit annoncer tout besoin incompatible et respecter la politique choisie.
- **Mémoire et démarrage.** Différer formatage humain, statistiques et services inutilisés. Mesurer le binaire livré, ses pages résidentes, les processus enfants et le démarrage jusqu’au premier échange. Repères historiques de 25 ms pour Foxhound et 21,4 ms pour Collie, cible de 10 ms pour chacun.
- **Mesure.** Comparer le chemin minimal avec et sans l’option installée. Compter les appels, octets, allocations, tâches, processus et écritures. Les compteurs propres à l’option doivent être nuls. Vérifier séparément qu’aucune régression de temps ou mémoire n’est détectable.

> **Quand rouvrir le choix d’architecture**  
> Si l’état persistant domine encore après optimisation, tester une lecture ponctuelle explicitement sans reprise, curseur durable, SQL ni destination persistante. Refuser les demandes incompatibles. N’adopter ce contrat distinct que sur gain mesuré, après décision du propriétaire.

---

## Ordre de livraison proposé

Faire précéder la reprise des grands chantiers par un cycle court de diagnostic et de corrections. Garder la campagne de confirmation séparée du développement. Aucune échéance de victoire ne peut être déduite des essais actuels.

### Les cinq premiers jours d’ingénierie

| Quand | Livrable | Décision attendue |
|---|---|---|
| J1 | Vérificateur indépendant, pagination complète, résultat minimum, refus distincts des faux succès, contrôles du moteur chaud. | Refuser un lot incomplet, un doublon substitué ou une action sans effet. |
| J2 | Correction de la cible mobile dans Collie et de la visibilité des lots SQLite. Tests de reprise et de la file sans crédit. | Protéger les trois cas d’action et le lecteur en direct. Isoler tout défaut distribué restant. |
| J3 | Profils CPU et allocations par étape sur liens seuls, puis texte et Markdown. Essai du chemin simplifié. | Conserver les gains à sortie identique. Trouver la part de calcul réellement récupérable. |
| J4 | Profil des écritures SQLite et essai de regroupement. Mesure des gestes et du relais à contenu égal. | Chiffrer le temps par page des opérations en série, le coût de fermeture et la part propre au relais. |
| J5 | Comparaison des threads et de la mémoire, puis bilan des expériences terminées. | Choisir le réglage soutenable. S’il manque une preuve, conserver le réglage actuel et budgéter la suite. |

Le calendrier limite le premier cycle. Chiffrer les corrections restantes à J5 et prévoir la campagne statistique séparément.

### La suite, avec un résultat visible à chaque étape

1. **Lecture et actions fiables.** Livrer URL, fichier, carte et lots, puis le parcours Collie avec confirmation. Démontrer les options inactives et les erreurs explicites sur les quatre interfaces.
2. **Échelle et rendu.** Traiter les gros volumes, le démarrage et le recyclage des navigateurs. Éprouver pertes de connexion, reprises et annulations. Vérifier les effets par un client indépendant.
3. **Documents et services.** Livrer les formats, citations, suivi, compatibilité HTTP, recherche et connecteurs par usages prouvés. Ajouter les preuves de provenance, de rejeu et les contradictions entre sources.
4. **Confirmation.** Rejouer les scénarios communs après stabilisation, avec 20 répétitions propres pour la mémoire résidente. Publier toutes les configurations et ouvrir la fenêtre de revue de 14 jours prévue pour les concurrents avant toute annonce comparative.

---

## Arbitrages après recoupement

Les quatre évaluations initiales et la revue comparative ultérieure couvrent trois familles de modèles. Pour départager leurs propositions, j’ai retenu les observations reproductibles, puis les contrats du produit et les hypothèses que l’on peut tester.

| Apport des rapports | Décision proposée après vérification |
|---|---|
| **Gemini 4 Neon** · CPU, état, navigateur et seconde lecture des dépôts | Garder les pistes sur les liens et les threads. Mesurer SQLite et le relais. Les contrôles des 1 001 articles et du démarrage à chaud imposent de vérifier la sortie et le processus réels. |
| **Astra 6.3** · architecture, trois inventaires et contre-exemples | Préserver le moteur commun, la frontière entre client et moteur et l’isolation. Corriger la visibilité et les résultats trompeurs. Éprouver la file saturée. |
| **Fable 5.2** · comparaison indépendante des contrats et des coûts | Exiger les mêmes sorties, l’appel SDK réel, les coûts du client et les capacités externes déclarées. Réserver le chemin sans état à une expérience conditionnelle. |

### Arbitrages ouverts et décisions déjà prises

- **Architecture.** Je recommande de maintenir la reprise à `off`, d’attendre les mesures pour fixer les threads et de préserver l’attente d’unicité. Les projections de 26 000 à 35 000 pages/s et le gain réseau annoncé restent à démontrer.
- **Périmètre.** Réutiliser la matrice V1. Webclaw figure déjà dans le travail de comparaison prévu par le ticket 4744. Son ajout aux 22 références officielles reste à décider. Je le recommande pour ses usages documentaires. Garder les exclusions sur le résumé libre d’une page et le jugement du succès par un modèle.
- **Qualité · accord antérieur à appliquer.** Sur 13 pages, le processus a alloué au total 234,45 octets par octet entrant. Isoler leur origine avant de reconsidérer le plafond de 2×. Distinguer une trace par navigation, une supplémentaire si le consentement intervient et les reprises de filtrage. Différer les plafonds définitifs jusqu’aux mesures propres. Les ratios concurrentiels relèvent du banc de mesure.

### Sources à relire

[Étude comparative et contrôles](../2026-12-12-foxhound-comparative-audit/README.md) · Dossier de preuves et inventaires (archive locale) · [Périmètre V1](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0037-v1-scope-matrix.md) · [Méthode de mesure](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0025-benchmark-per-verified-result-on-the-proving-ground.md) · [Reprise](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0142-a-runs-state-lives-in-memory-its-run-file-is-written-in-batches-and-a-clean-stop-writes-everything.md) · [Contrôle des gestes](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0019-direct-cdp-driver-with-the-guard-as-reference.md)

Le dossier compare [Foxhound](../2026-12-12-foxhound-comparative-audit/FOXHOUND.md), [Firecrawl Local 0.1.1 et l’API auto-hébergée](../2026-12-12-foxhound-comparative-audit/FIRECRAWL.md), [Webclaw 0.7.7](../2026-12-12-foxhound-comparative-audit/WEBCLAW.md) et [Spider 2.54.9](../2026-12-12-foxhound-comparative-audit/SPIDER.md). Les chiffres de débit HTTP proviennent de Spider 2.53.9. Aucun nouveau classement chronométré ni changement produit n’accompagne cette proposition.

[Grille des 40 chantiers](grille-foxhound-collie.csv) · Version interactive (export HTML local)
