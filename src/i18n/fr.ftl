# Ce qu'un satellite dit aux gens, en français. Phrases courtes, sans tiret cadratin.

pairing-code-shown = Pour appairer cet appareil, saisissez ce code dans Nestor :
# Dit à voix haute, chiffre par chiffre. La voix fournie joue un extrait enregistré pour chaque texte entre
# les chiffres (voice/, enregistré par scripts/voice.py de nestor-satellite-python) : le réenregistrer après une modification.
pairing-code-spoken = Code d'appairage : { $digits }. Je répète : { $digits }.
# Dit à voix haute par un appareil réveillé quand Nestor est injoignable, d'un seul extrait enregistré : le réenregistrer après une modification.
core-unreachable-spoken = Je n'arrive pas à joindre Nestor pour le moment.
pairing-headless = Cet appareil n'a ni écran ni voix : pour l'appairer, créez un code d'enrôlement dans Nestor et renseignez NESTOR_PAIRING_URI.
pairing-paired = Appairé avec Nestor.
pairing-expired = Le code d'appairage a expiré. En voici un nouveau.
pairing-refused = { $reason ->
        [expired] Ce code d'enrôlement a expiré.
        [used] Ce code d'enrôlement a déjà servi.
        [cancelled] Ce code d'enrôlement a été annulé.
       *[unknown] Ce code d'enrôlement n'est pas valide.
    } Utilisez plutôt le code de l'appareil.
pairing-already-refused = Ce code d'enrôlement a déjà été refusé.
pairing-rate-limited = Trop de codes erronés. Nouvel essai dans { $seconds } s.
pairing-busy = Trop d'appareils attendent d'être appairés. Nouvel essai dans { $seconds } s.
identify-requested = Nestor demande à cet appareil de se signaler.

error-protocol-unsupported = Nestor ne parle pas le protocole de cet appareil : mettez à jour l'appareil ou Nestor.
error-pairing-refused = Nestor a refusé la demande d'appairage : mettez à jour l'appareil.
error-not-pairing = Cet appareil n'attend pas de code.
error-method-not-declared = Cet appareil n'accepte pas de code d'enrôlement de cette façon.
error-enrollment-code = Un code d'enrôlement compte 8 lettres et chiffres, comme K7QF-2M9X.
error-other-core = Cette URI d'appairage est celle d'un autre Nestor.
error-token-refused = Nestor ne connaît plus cet appareil : appairez-le à nouveau.
error-replaced = Une autre connexion de cet appareil a pris le relais : celle-ci s'arrête.
error-unreachable = Nestor est injoignable.

link-insecure = Nestor ne laisse pas cet appareil filmer sur une connexion non chiffrée : joignez Nestor en https.
ice-skipped = Cet appareil n'utilise pas { $url } : il ne joint les serveurs STUN et TURN qu'en UDP, par une URL qu'il sait lire, avec les identifiants qu'exige un serveur TURN.
media-refused = Nestor a demandé une caméra ou un appel que cet appareil n'a pas le droit ou pas les moyens de donner : refusé.
media-failed = Une session avec Nestor a échoué ({ $error }).
media-timed-out = La session a atteint sa limite de { $seconds } s : terminée.

microphone-failed = Le micro a échoué ({ $error }) : nouvel essai dans { $seconds } s.
waking = { $state ->
        [awake] J'écoute.
       *[asleep] Endormi.
    }
core-unreachable = Réveillé, mais Nestor est injoignable : retour au sommeil.
wake-not-allowed = Réveillé, mais Nestor ne prend pas le micro de cet appareil : retour au sommeil.
wake-in-call = Pas réveillé : un appel a le micro.
wake-word-refused = Un mot de réveil entendu que Nestor ne peut pas recevoir ({ $error }) : ignoré.
wake-detection-failed = La détection du mot de réveil ou de la voix a planté : cet appareil ne se réveille plus qu'à la main.
wake-word-applied = Mot de réveil « { $word } », entendu par { $engine ->
        [model] son modèle entraîné
        [keywords] repérage de mots-clés
       *[none] rien : réveil à la main seulement
    }.
wake-word-degraded = Mot de réveil « { $word } », entendu par { $engine ->
        [model] son modèle entraîné
        [keywords] repérage de mots-clés
       *[none] rien : réveil à la main seulement
    } ({ $error }).

tool-failed = L'outil { $name } a échoué : { $error }
