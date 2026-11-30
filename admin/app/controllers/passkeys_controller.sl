# Passkeys - the WebAuthn credentials that open this console (see
# AdminPasskeys). Listing, adding and removing them needs a signed-in
# session like every other page; the sign-in ceremony is SessionController's.

class PasskeysController < Controller
  static {
    this.layout = "application"
  }

  # GET /passkeys
  def index
    this._load()
  end

  # POST /passkeys/options -- creation options for navigator.credentials.create()
  def options
    return render_json({ "error": AdminPasskeys.setup_hint() }, 422) unless AdminPasskeys.configured?()

    result = AdminPasskeys.registration_options(req["headers"]["origin"].to_s)
    AdminPasskeys.store_challenge("register", result)
    return render_json(result["options"])
  end

  # POST /passkeys -- the browser's new credential, as JSON
  def create
    payload = req["json"] ?? {}
    pending = AdminPasskeys.take_challenge("register")
    return render_json({ "error": "The request expired. Try again." }, 422) if pending.nil?

    record = AdminPasskeys.verify_registration(payload["credential"] ?? {}, pending)
    return render_json({ "error": "The passkey could not be verified." }, 422) if record.nil?

    AdminPasskeys.add(record, payload["name"].to_s)
    return render_json({ "ok": true })
  end

  # DELETE /passkeys/:id
  def delete
    removed = AdminPasskeys.remove(params["id"].to_s)
    this._load()
    @flash_notice = removed ? "passkey removed" : ""
    @flash_error = removed ? "" : "no such passkey"
    return render("passkeys/index", { "layout": false }) if req["headers"]["hx-request"] == "true"
    return render("passkeys/index")
  end

  def _load
    @title = "Passkeys"
    @databases = AdminContext.database_names()
    @flash_error = ""
    @flash_notice = ""
    @solidb_down = false
    @passkeys = AdminPasskeys.all()
    @configured = AdminPasskeys.configured?()
    @setup_hint = AdminPasskeys.setup_hint()
    @rp_ids = AdminPasskeys.rp_ids()
    @passkeys_only = AdminPasskeys.passkeys_only?()
  end
end
