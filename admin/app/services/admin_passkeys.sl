# app/services/admin_passkeys.sl
#
# Passkeys (WebAuthn) for the admin UI's own sign-in, next to or instead of
# ADMIN_UI_PASSWORD. The ceremonies themselves are Soli's native `WebAuthn`
# class; this file keeps what it leaves to the app: where the relying party
# lives, the pending challenge, and the registered passkeys.
#
# The passkeys live in a JSON file of this app (ADMIN_UI_PASSKEYS_FILE,
# default storage/admin_passkeys.json), not in SoliDB: the Connection page can
# point a session at another server, and the door of this console must not
# move with it -- nor be shut when SoliDB is down.
#
# Configuration:
#
#   ADMIN_UI_WEBAUTHN_RP_ID     the domain passkeys are scoped to
#                               (default: the first SOLI_APP_HOSTS entry)
#   ADMIN_UI_WEBAUTHN_ORIGINS   comma-separated exact origins
#                               (default: https://<each SOLI_APP_HOSTS entry>)
#   ADMIN_UI_PASSKEYS_ONLY=1    once a passkey is registered, the password no
#                               longer signs in (it still does while none is,
#                               so the first passkey can be added)

class AdminPasskeys
  # How long a ceremony may take between its options and its response.
  static def challenge_ttl()
    return 300
  end

  static def challenge_key()
    return "admin_ui_webauthn_challenge"
  end

  # The one account this console has: the user handle every passkey carries.
  static def user_handle()
    return "solidb-admin-ui"
  end

  # Resolve `{database}` with db_name(), since getenv is process-wide. The
  # test runner gives each parallel worker its own database, and so its own
  # store -- a passkey one worker registers must not put the login gate in
  # front of another worker's requests.
  static def store_path()
    configured = getenv("ADMIN_UI_PASSKEYS_FILE").to_s.trim()
    return "storage/admin_passkeys.json" if configured.blank?

    return configured unless configured.contains("{database}")
    return configured.replace("{database}", db_name())
  end

  static def app_hosts()
    hosts = getenv("SOLI_APP_HOSTS").to_s.split(",").map do |host| host.trim() end
    return hosts.filter do |host| !host.blank? end
  end

  # The relying-party id for a ceremony started from `origin` (the request's
  # Origin header), or "" when nothing says which domain this is.
  #
  # The console answers under several names (db.solisoft.test in dev, the
  # production host elsewhere), and a browser refuses an RP id that is not its
  # page's domain or a parent of it. So an origin this console accepts names its
  # own host; ADMIN_UI_WEBAUTHN_RP_ID, when set, wins (a parent domain shared by
  # every name); otherwise the first SOLI_APP_HOSTS entry. A passkey belongs to
  # the RP id it was registered under, so one added on db.solisoft.test signs in
  # there and not on another name.
  static def rp_id(origin = "")
    configured = getenv("ADMIN_UI_WEBAUTHN_RP_ID").to_s.trim()
    return configured unless configured.blank?

    if AdminPasskeys.origins().includes?(origin.to_s)
      return AdminPasskeys.host_of(origin.to_s)
    end

    hosts = AdminPasskeys.app_hosts()
    return "" if hosts.length() == 0
    return hosts[0].split(":")[0]
  end

  # "https://db.solisoft.test:8443" -> "db.solisoft.test"
  static def host_of(origin)
    return origin.split("://").last.split("/")[0].split(":")[0]
  end

  # The domains passkeys can be registered under, for display.
  static def rp_ids()
    configured = getenv("ADMIN_UI_WEBAUTHN_RP_ID").to_s.trim()
    return [configured] unless configured.blank?

    return AdminPasskeys.origins().map do |origin| AdminPasskeys.host_of(origin) end
  end

  # The exact origins a ceremony may come from: scheme, host and port.
  static def origins()
    configured = getenv("ADMIN_UI_WEBAUTHN_ORIGINS").to_s.split(",").map do |origin| origin.trim() end
    configured = configured.filter do |origin| !origin.blank? end
    return configured if configured.length() > 0

    return AdminPasskeys.app_hosts().map do |host| "https://" + host end
  end

  # Passkeys need a domain and an origin; without them the UI says so
  # instead of offering a ceremony every browser would refuse.
  static def configured?()
    return !AdminPasskeys.rp_id().blank? && AdminPasskeys.origins().length() > 0
  end

  static def setup_hint()
    return "set SOLI_APP_HOSTS (or ADMIN_UI_WEBAUTHN_RP_ID and ADMIN_UI_WEBAUTHN_ORIGINS) " +
           "to the HTTPS host this console is served under"
  end

  static def passkeys_only?()
    flag = getenv("ADMIN_UI_PASSKEYS_ONLY").to_s.trim().downcase()
    return ["1", "true", "yes"].includes?(flag)
  end

  # --- Store -----------------------------------------------------------------

  # Every registered passkey, oldest first.
  static def all()
    path = AdminPasskeys.store_path()
    return [] unless File.exists(path)

    parsed = JSON.parse(File.read(path)) rescue nil
    return [] if parsed.nil?
    return parsed["passkeys"] ?? []
  end

  static def any?()
    return AdminPasskeys.all().length() > 0
  end

  static def lookup(credential_id)
    return nil if credential_id.to_s.blank?

    for passkey in AdminPasskeys.all()
      return passkey if passkey["credential_id"] == credential_id
    end
    return nil
  end

  static def save_all(passkeys)
    path = AdminPasskeys.store_path()
    parts = path.split("/")
    mkdir_p(parts.take(parts.length() - 1).join("/")) if parts.length() > 1
    # Written beside and renamed over: a crash mid-write leaves the old file.
    File.write(path + ".tmp", JSON.stringify({ "passkeys": passkeys }))
    File.rename(path + ".tmp", path)
  end

  # Keep what `WebAuthn.verify_registration` returned.
  static def add(record, name)
    passkeys = AdminPasskeys.all()
    label = name.to_s.trim()
    label = "passkey " + (passkeys.length() + 1).to_s if label.blank?
    passkeys.push({
      "credential_id": record["credential_id"],
      "public_key": record["public_key"],
      "algorithm": record["algorithm"],
      "sign_count": record["sign_count"] ?? 0,
      "transports": record["transports"] ?? [],
      "backed_up": record["backed_up"] ?? false,
      "name": label,
      "created_at": DateTime.utc.to_iso,
      "last_used_at": ""
    })
    AdminPasskeys.save_all(passkeys)
  end

  # True when a passkey with that id was removed.
  static def remove(credential_id)
    passkeys = AdminPasskeys.all()
    kept = passkeys.filter do |passkey| passkey["credential_id"] != credential_id end
    return false if kept.length() == passkeys.length()

    AdminPasskeys.save_all(kept)
    return true
  end

  static def touch(credential_id, sign_count)
    passkeys = AdminPasskeys.all().map do |passkey|
      if passkey["credential_id"] == credential_id
        passkey["sign_count"] = sign_count
        passkey["last_used_at"] = DateTime.utc.to_iso
      end
      passkey
    end
    AdminPasskeys.save_all(passkeys)
  end

  # --- Ceremonies --------------------------------------------------------------

  # Keep the ceremony this session started: its challenge, and the RP id it
  # was issued for, which the response must then be verified against.
  # `purpose` is "register" or "login", so a challenge issued for one cannot
  # answer the other.
  static def store_challenge(purpose, result)
    session_set(AdminPasskeys.challenge_key(), {
      "challenge": result["challenge"],
      "rp_id": result["rp_id"],
      "purpose": purpose,
      "expires_at": DateTime.utc.to_unix + AdminPasskeys.challenge_ttl()
    })
  end

  # The pending ceremony for `purpose` ({challenge, rp_id}), deleted before
  # anything is checked: one challenge answers one response. Nil when there is
  # none, it was issued for the other ceremony, or it expired.
  static def take_challenge(purpose)
    stored = session_get(AdminPasskeys.challenge_key()) rescue nil
    session_delete(AdminPasskeys.challenge_key())
    return nil if stored.nil?
    return nil unless stored["purpose"] == purpose
    return nil if (stored["expires_at"] ?? 0).to_i < DateTime.utc.to_unix

    return stored
  end

  # {options, challenge, rp_id} for navigator.credentials.create().
  static def registration_options(origin)
    rp = AdminPasskeys.rp_id(origin)
    exclude = AdminPasskeys.all().map do |passkey| passkey["credential_id"] end
    result = WebAuthn.registration_options({
      "rp_id": rp,
      "rp_name": "SoliDB admin",
      "user_id": AdminPasskeys.user_handle(),
      "user_name": "admin",
      "display_name": "SoliDB admin",
      "exclude_credentials": exclude,
      "user_verification": "required"
    })
    result["rp_id"] = rp
    return result
  end

  # {options, challenge, rp_id} for navigator.credentials.get().
  static def authentication_options(origin)
    rp = AdminPasskeys.rp_id(origin)
    result = WebAuthn.authentication_options({
      "rp_id": rp,
      "user_verification": "required"
    })
    result["rp_id"] = rp
    return result
  end

  # The registration record, or nil when the response does not verify.
  static def verify_registration(credential, pending)
    return WebAuthn.verify_registration(credential, {
      "challenge": pending["challenge"],
      "origins": AdminPasskeys.origins(),
      "rp_id": pending["rp_id"],
      "require_user_verification": true
    }) rescue nil
  end

  # True when `credential` answers the pending ceremony with a registered
  # passkey. Every failure is the same false: unknown credential, bad
  # signature, foreign user handle, a counter that went backwards (a cloned
  # authenticator).
  static def verify_authentication(credential, pending)
    passkey = AdminPasskeys.lookup((credential ?? {})["id"].to_s)
    return false if passkey.nil?

    result = WebAuthn.verify_authentication(credential, {
      "challenge": pending["challenge"],
      "origins": AdminPasskeys.origins(),
      "rp_id": pending["rp_id"],
      "require_user_verification": true,
      "public_key": passkey["public_key"],
      "sign_count": (passkey["sign_count"] ?? 0).to_i,
      "credential_id": passkey["credential_id"]
    }) rescue nil
    return false if result.nil?
    return false if result["counter_regressed"]
    return false unless result["user_handle"] == AdminPasskeys.user_handle()

    AdminPasskeys.touch(passkey["credential_id"], result["sign_count"])
    return true
  end
end
