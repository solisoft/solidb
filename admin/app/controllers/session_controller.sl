# Login for the admin UI itself. See AdminAuth for why this exists: the app
# holds a SoliDB administrator credential and acts under it for whoever is
# browsing, so it needs a door of its own.

class SessionController < Controller
  static {
    this.layout = "application"
  }

  # GET /login
  def new
    this._ctx()
    return redirect(databases_path()) if AdminAuth.logged_in?()
    return render("session/new")
  end

  # POST /login
  def create
    this._ctx()
    unless AdminAuth.password_login_allowed?()
      @login_error = "no ADMIN_UI_PASSWORD is configured on this server"
      @login_error = "sign in with a passkey" if AdminAuth.password_configured?()
      return render("session/new")
    end
    # Checked before the password is: a throttled address learns nothing,
    # not even whether this guess was right.
    wait = AdminAuth.login_wait(req)
    if wait > 0
      @login_error = "too many failed attempts -- try again in " + ((wait + 59) / 60).to_s + " min"
      response = render("session/new")
      response["status"] = 429
      return response
    end
    unless AdminAuth.password_matches?(params["password"].to_s)
      AdminAuth.count_failed_login(req)
      # Deliberately says nothing about what was wrong.
      @login_error = "incorrect password"
      return render("session/new")
    end
    AdminAuth.open_session()
    return redirect(databases_path())
  end

  # POST /login/passkey/options -- request options for navigator.credentials.get()
  def passkey_options
    return render_json({ "error": "Passkeys are not set up on this server." }, 404) unless AdminPasskeys.configured?()

    result = AdminPasskeys.authentication_options(req["headers"]["origin"].to_s)
    AdminPasskeys.store_challenge("login", result)
    return render_json(result["options"])
  end

  # POST /login/passkey -- the browser's assertion. Every failure gets the
  # same answer, so it says nothing about which passkeys exist.
  def passkey_create
    if AdminAuth.login_wait(req) > 0
      return render_json({ "error": "Too many failed attempts. Try again later." }, 429)
    end

    pending = AdminPasskeys.take_challenge("login")
    verified = !pending.nil? && AdminPasskeys.verify_authentication(req["json"] ?? {}, pending)
    unless verified
      AdminAuth.count_failed_login(req)
      return render_json({ "error": "Passkey sign-in failed." }, 401)
    end

    AdminAuth.open_session()
    return render_json({ "redirect": databases_path() })
  end

  # POST /logout
  def destroy
    session_delete(AdminAuth.session_key())
    session_regenerate
    return redirect("/login")
  end

  def _ctx
    @title = "Sign in"
    @db = ""
    @databases = []
    @login_error = ""
    # The password form stays unless ADMIN_UI_PASSKEYS_ONLY retired it: with no
    # password configured, submitting it says so.
    @password_login = !(AdminPasskeys.passkeys_only?() && AdminPasskeys.any?())
    @passkey_login = AdminPasskeys.configured?() && AdminPasskeys.any?()
    # No sidebar, no database picker, no connection indicator on the sign-in
    # page. Beyond looking wrong, the nav partial fires an `hx-trigger="load"`
    # request that, without a session, comes back 401 + HX-Redirect: /login —
    # htmx then navigates to /login, which renders the nav again. That is a
    # self-sustaining refresh loop on the sign-in page itself.
    @hide_chrome = true
  end
end
