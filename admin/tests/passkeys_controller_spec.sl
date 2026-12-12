# Passkeys for the console's own sign-in (AdminPasskeys, PasskeysController,
# SessionController#passkey_*).
#
# No authenticator runs here, so a successful ceremony is not driven end to
# end; what is pinned is everything around it: where the relying party comes
# from, the store, the single-use challenge, and that every forged or stale
# response is refused.
#
# The store is `.env.test`'s ADMIN_UI_PASSKEYS_FILE. It is emptied after each
# test: while it holds a passkey the gate asks for a login, and the rest of the
# suite drives the controllers without one.

def sample_record(credential_id)
  return {
    "credential_id": credential_id,
    "public_key": "pQECAyYgASFYIA",
    "algorithm": -7,
    "sign_count": 0,
    "transports": ["internal"],
    "backed_up": true
  }
end

def pending_login()
  return { "challenge": "abc", "rp_id": "admin.example.test" }
end

def json_post(path, body)
  set_header("Content-Type", "application/json")
  return post(path, JSON.stringify(body))
end

describe("Passkeys") do
  before_each() do
    as_guest()
    clear_headers()
    AdminPasskeys.save_all([])
  end

  after_each() do
    AdminPasskeys.save_all([])
  end

  describe("configuration") do
    test("takes the relying party and origins from SOLI_APP_HOSTS") do
      assert_eq(AdminPasskeys.store_path(), "storage/test_" + db_name() + "_passkeys.json")
      assert_eq(AdminPasskeys.rp_id(), "admin.example.test")
      assert_eq(AdminPasskeys.origins(), ["https://admin.example.test"])
      assert(AdminPasskeys.configured?())
    end

    # The console answers under several names; a browser refuses an RP id
    # that is not its page's domain, so each accepted origin names its own.
    test("an accepted origin names its own host as the relying party") do
      assert_eq(AdminPasskeys.rp_id("https://admin.example.test"), "admin.example.test")
      assert_eq(AdminPasskeys.host_of("https://db.example.test:8443/x"), "db.example.test")
      assert_eq(AdminPasskeys.rp_ids(), ["admin.example.test"])
    end

    test("an origin it does not accept falls back to the first host") do
      assert_eq(AdminPasskeys.rp_id("https://evil.example"), "admin.example.test")
      assert_eq(AdminPasskeys.rp_id(""), "admin.example.test")
    end

    test("keeps the password while ADMIN_UI_PASSKEYS_ONLY is unset") do
      assert_not(AdminPasskeys.passkeys_only?())
    end

    test("a registered passkey is a way to sign in") do
      assert_not(AdminAuth.login_configured?())
      AdminPasskeys.add(sample_record("cred-a"), "laptop")
      assert(AdminAuth.login_configured?())
    end
  end

  describe("store") do
    test("adds, finds, touches and removes a passkey") do
      AdminPasskeys.add(sample_record("cred-a"), "laptop")
      AdminPasskeys.add(sample_record("cred-b"), "")
      assert_eq(AdminPasskeys.all().length(), 2)
      assert_eq(AdminPasskeys.lookup("cred-a")["name"], "laptop")
      assert_eq(AdminPasskeys.lookup("cred-b")["name"], "passkey 2")
      assert(AdminPasskeys.lookup("cred-c").nil?)
      assert(AdminPasskeys.lookup("").nil?)

      AdminPasskeys.touch("cred-a", 7)
      assert_eq(AdminPasskeys.lookup("cred-a")["sign_count"], 7)
      assert_not(AdminPasskeys.lookup("cred-a")["last_used_at"].blank?)

      assert(AdminPasskeys.remove("cred-a"))
      assert_not(AdminPasskeys.remove("cred-a"))
      assert_eq(AdminPasskeys.all().length(), 1)
    end

    test("an unreadable store holds no passkey") do
      File.write(AdminPasskeys.store_path(), "not json")
      assert_eq(AdminPasskeys.all(), [])
    end
  end

  describe("challenges") do
    test("a challenge answers its own ceremony once") do
      AdminPasskeys.store_challenge("login", { "challenge": "abc", "rp_id": "admin.example.test" })
      pending = AdminPasskeys.take_challenge("login")
      assert_eq(pending["challenge"], "abc")
      assert_eq(pending["rp_id"], "admin.example.test")
      assert(AdminPasskeys.take_challenge("login").nil?)
    end

    test("a challenge issued for registration does not answer a sign-in") do
      AdminPasskeys.store_challenge("register", { "challenge": "abc", "rp_id": "admin.example.test" })
      assert(AdminPasskeys.take_challenge("login").nil?)
    end
  end

  describe("verification") do
    test("an unknown credential does not sign in") do
      assert_not(AdminPasskeys.verify_authentication({ "id": "nope" }, pending_login()))
      assert_not(AdminPasskeys.verify_authentication(nil, pending_login()))
    end

    test("a forged assertion for a registered passkey does not sign in") do
      AdminPasskeys.add(sample_record("cred-a"), "laptop")
      forged = {
        "id": "cred-a", "rawId": "cred-a", "type": "public-key",
        "response": { "clientDataJSON": "e30", "authenticatorData": "AA", "signature": "AA" }
      }
      assert_not(AdminPasskeys.verify_authentication(forged, pending_login()))
      assert_eq(AdminPasskeys.lookup("cred-a")["last_used_at"], "")
    end

    test("a forged registration is refused") do
      assert(AdminPasskeys.verify_registration({ "id": "x", "type": "public-key" }, pending_login()).nil?)
    end
  end

  describe("GET /passkeys") do
    test("lists the registered passkeys") do
      response = get("/passkeys")
      assert_eq(res_status(response), 200)
      assert_contains(res_body(response), "Add a passkey")
      assert_contains(res_body(response), "no passkeys")
      assert_eq(assigns()["rp_ids"], ["admin.example.test"])
    end
  end

  describe("POST /passkeys/options") do
    test("returns creation options for the configured relying party") do
      response = json_post("/passkeys/options", {})
      assert_eq(res_status(response), 200)
      options = res_json(response)
      assert_eq(options["rp"]["id"], "admin.example.test")
      assert_not(options["challenge"].blank?)
    end
  end

  describe("POST /passkeys") do
    test("refuses a credential without a pending challenge") do
      response = json_post("/passkeys", { "credential": { "id": "x" }, "name": "laptop" })
      assert_eq(res_status(response), 422)
      assert_eq(AdminPasskeys.all().length(), 0)
    end

    test("refuses a credential that does not verify") do
      json_post("/passkeys/options", {})
      response = json_post("/passkeys", { "credential": { "id": "x", "type": "public-key" }, "name": "laptop" })
      assert_eq(res_status(response), 422)
      assert_eq(AdminPasskeys.all().length(), 0)
    end
  end

  describe("DELETE /passkeys/:id") do
    test("says when there is no such passkey") do
      response = delete("/passkeys/nope")
      assert_eq(res_status(response), 200)
      assert_eq(assigns()["flash_error"], "no such passkey")
    end
  end

  describe("sign-in") do
    test("the sign-in routes are public") do
      assert(AdminAuth.public_path?("/login/passkey"))
      assert(AdminAuth.public_path?("/login/passkey/options"))
      assert_not(AdminAuth.public_path?("/passkeys"))
    end

    test("returns request options") do
      response = json_post("/login/passkey/options", {})
      assert_eq(res_status(response), 200)
      assert_eq(res_json(response)["rpId"], "admin.example.test")
    end

    test("a forged assertion gets the one failure answer") do
      json_post("/login/passkey/options", {})
      response = json_post("/login/passkey", { "id": "nope", "type": "public-key" })
      assert_eq(res_status(response), 401)
      assert_eq(res_json(response)["error"], "Passkey sign-in failed.")
    end

    test("the sign-in page offers no passkey button while none is registered") do
      body = res_body(get("/login"))
      assert_not(body.includes?("Sign in with a passkey"))
    end
  end
end
