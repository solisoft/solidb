// Passkeys (WebAuthn) for the admin console's own sign-in.
//
// Delegated listeners on document, so the forms work whether the page was
// loaded whole or swapped into #content by htmx:
//
//   form[data-passkey-register]   /passkeys: adds a passkey
//   [data-passkey-login]          /login: signs in with one
//
// Errors go to the nearest [data-passkey-error]. The requests are same-origin
// JSON POSTs, which the CSRF origin check accepts.
(function () {
  "use strict";

  if (window.__adminPasskeys) return;
  window.__adminPasskeys = true;

  function toBuffer(base64url) {
    var base64 = base64url.replace(/-/g, "+").replace(/_/g, "/");
    while (base64.length % 4) base64 += "=";
    var binary = atob(base64);
    var bytes = new Uint8Array(binary.length);
    for (var i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
    return bytes.buffer;
  }

  function toBase64url(buffer) {
    var bytes = new Uint8Array(buffer);
    var binary = "";
    for (var i = 0; i < bytes.length; i++) binary += String.fromCharCode(bytes[i]);
    return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
  }

  function descriptors(list) {
    return (list || []).map(function (item) {
      return Object.assign({}, item, { id: toBuffer(item.id) });
    });
  }

  function creationOptions(json) {
    if (PublicKeyCredential.parseCreationOptionsFromJSON) {
      return PublicKeyCredential.parseCreationOptionsFromJSON(json);
    }
    return Object.assign({}, json, {
      challenge: toBuffer(json.challenge),
      user: Object.assign({}, json.user, { id: toBuffer(json.user.id) }),
      excludeCredentials: descriptors(json.excludeCredentials)
    });
  }

  function requestOptions(json) {
    if (PublicKeyCredential.parseRequestOptionsFromJSON) {
      return PublicKeyCredential.parseRequestOptionsFromJSON(json);
    }
    return Object.assign({}, json, {
      challenge: toBuffer(json.challenge),
      allowCredentials: descriptors(json.allowCredentials)
    });
  }

  function credentialJSON(credential) {
    if (typeof credential.toJSON === "function") return credential.toJSON();
    var response = credential.response;
    var json = {
      id: credential.id,
      rawId: toBase64url(credential.rawId),
      type: credential.type,
      authenticatorAttachment: credential.authenticatorAttachment || null,
      clientExtensionResults: credential.getClientExtensionResults(),
      response: { clientDataJSON: toBase64url(response.clientDataJSON) }
    };
    if (response.attestationObject) {
      json.response.attestationObject = toBase64url(response.attestationObject);
      json.response.transports = response.getTransports ? response.getTransports() : [];
    } else {
      json.response.authenticatorData = toBase64url(response.authenticatorData);
      json.response.signature = toBase64url(response.signature);
      json.response.userHandle = response.userHandle ? toBase64url(response.userHandle) : null;
    }
    return json;
  }

  function post(url, body) {
    return fetch(url, {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json", Accept: "application/json" },
      body: JSON.stringify(body || {})
    }).then(function (response) {
      return response.json().catch(function () { return {}; }).then(function (json) {
        if (!response.ok) throw new Error(json.error || "Request failed (" + response.status + ")");
        return json;
      });
    });
  }

  function showError(root, error) {
    var slot = root.querySelector("[data-passkey-error]") || document.querySelector("[data-passkey-error]");
    // Closing the browser prompt is not an error worth showing.
    if (!slot || (error && (error.name === "NotAllowedError" || error.name === "AbortError"))) return;
    slot.textContent = error && error.message ? error.message : String(error);
    slot.classList.remove("hidden");
  }

  function supported() {
    return !!(window.PublicKeyCredential && navigator.credentials);
  }

  document.addEventListener("submit", function (event) {
    var form = event.target.closest && event.target.closest("form[data-passkey-register]");
    if (!form) return;
    event.preventDefault();
    if (!supported()) return showError(form, new Error("This browser does not support passkeys."));
    var name = form.elements.name ? form.elements.name.value : "";
    post("/passkeys/options")
      .then(function (options) {
        return navigator.credentials.create({ publicKey: creationOptions(options) });
      })
      .then(function (credential) {
        return post("/passkeys", { credential: credentialJSON(credential), name: name });
      })
      .then(function () { window.location.reload(); })
      .catch(function (error) { showError(form, error); });
  });

  document.addEventListener("click", function (event) {
    var button = event.target.closest && event.target.closest("[data-passkey-login]");
    if (!button) return;
    event.preventDefault();
    var root = button.closest("[data-passkeys]") || document;
    if (!supported()) return showError(root, new Error("This browser does not support passkeys."));
    post("/login/passkey/options")
      .then(function (options) {
        return navigator.credentials.get({ publicKey: requestOptions(options) });
      })
      .then(function (credential) { return post("/login/passkey", credentialJSON(credential)); })
      .then(function (result) { window.location.assign(result.redirect || "/"); })
      .catch(function (error) { showError(root, error); });
  });
})();
