# View helpers of the SDBQL reference (app/views/sdbql/).

# The words a row of the function index is found by: the function's name, its
# aliases and its summary, lower-cased.
def sdbql_terms(entry)
    return (entry["name"] + " " + entry["aliases"].join(" ") + " " + entry["summary"]).downcase()
end

# Whether a function is called in another way than NAME(args) on values: as a
# COLLECT aggregate, or as a window function with OVER (…).
def sdbql_has_forms(forms)
    return (forms.length > 1 or forms[0] != "function")
end

# One sentence saying where a function can be called, as HTML.
def sdbql_forms_sentence(forms)
    aggregate = "<a href=\"/docs/sdbql/collect\">COLLECT aggregate</a>"
    window = "<a href=\"/docs/sdbql/window-functions\">window function</a>"
    on_values = forms.includes?("function")
    in_collect = forms.includes?("aggregate")
    over = forms.includes?("window")

    return "Works on an array, as a " + aggregate + " and as a " + window + "." if on_values and in_collect and over
    return "Works on an array and as a " + aggregate + "." if on_values and in_collect
    return "Works on an array and as a " + window + "." if on_values and over
    return "A " + aggregate + " and a " + window + ": it has no meaning outside them." if in_collect and over
    return "A " + aggregate + ": call it in <code>COLLECT … AGGREGATE</code>, once per group." if in_collect

    return "A " + window + ": call it with <code>OVER (…)</code>."
end
