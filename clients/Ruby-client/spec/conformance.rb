# The shared conformance cases (../../conformance/cases.json, card #1233),
# replayed through this SDK. One line per case; exit status 1 when one fails.
#
#   SOLIDB_PORT=6745 bundle exec ruby spec/conformance.rb
#
# A plain script, not a spec: rspec's pattern (spec/**/*_spec.rb) leaves it out.
$LOAD_PATH.unshift(File.expand_path("../lib", __dir__))
require "json"
require "solidb"

HOST = ENV.fetch("SOLIDB_HOST", "127.0.0.1")
PORT = Integer(ENV.fetch("SOLIDB_PORT", "6745"))
USER = ENV.fetch("SOLIDB_USER", "admin")
PASSWORD = ENV.fetch("SOLIDB_PASSWORD", "admin")
CASES = ENV.fetch("SOLIDB_CASES", File.expand_path("../../conformance/cases.json", __dir__))

# Ruby's JSON reads integers past 2^53 as exact Integers, so the cases need
# no special parsing. Numbers compare by value (1 == 1.0), but a boolean is
# never a number.
def same(a, b)
  if a.is_a?(Numeric) && b.is_a?(Numeric)
    a == b
  elsif a.is_a?(Array) || b.is_a?(Array)
    a.is_a?(Array) && b.is_a?(Array) && a.size == b.size &&
      a.each_index.all? { |i| same(a[i], b[i]) }
  elsif a.is_a?(Hash) || b.is_a?(Hash)
    a.is_a?(Hash) && b.is_a?(Hash) && a.keys.map(&:to_s).sort == b.keys.map(&:to_s).sort &&
      a.all? { |k, v| same(v, fetch_key(b, k)) }
  else
    a.class == b.class && a == b
  end
end

def fetch_key(hash, key)
  hash.key?(key.to_s) ? hash[key.to_s] : hash[key.to_s.to_sym]
end

# Every field of `expected` is in `got`, with the same value.
def contains(got, expected)
  got.is_a?(Hash) && expected.all? { |k, v| (got.key?(k.to_s) || got.key?(k.to_s.to_sym)) && same(fetch_key(got, k), v) }
end

def show(v)
  JSON.generate(v)
rescue StandardError
  v.inspect
end

def run_step(client, db, step, tx)
  case step["op"]
  when "create_collection"
    client.create_collection(db, step["collection"])
  when "insert"
    client.insert(db, step["collection"], step["doc"])
  when "get"
    client.get(db, step["collection"], step["key"])
  when "update"
    client.update(db, step["collection"], step["key"], step["doc"], true)
  when "delete"
    client.delete(db, step["collection"], step["key"])
  when "query"
    client.query(db, step["sdbql"], step["bind_vars"] || {})
  when "create_index"
    client.create_index(db, step["collection"], step["name"], step["fields"], !!step["unique"])
  when "begin"
    tx[:id] = client.begin_transaction(db)
    nil
  when "commit"
    client.commit_transaction(tx[:id])
    tx[:id] = nil
  when "rollback"
    client.rollback_transaction(tx[:id])
    tx[:id] = nil
  when "auth"
    other = SoliDB::Client.new(HOST, PORT)
    begin
      other.connect
      other.auth("_system", step["user"], step["password"])
    ensure
      other.close
    end
    nil
  else
    raise "unknown op #{step['op']}"
  end
end

# Why `got` does not answer `step`, or nil.
def judge(step, got)
  if step.key?("expect") && !contains(got, step["expect"])
    return "got #{show(got)}, expected at least #{show(step['expect'])}"
  end
  if step.key?("expect_rows") && !same(got, step["expect_rows"])
    return "got rows #{show(got)}, expected #{show(step['expect_rows'])}"
  end
  if step.key?("expect_count")
    unless got.is_a?(Array) && got.size == step["expect_count"]
      return "got #{got.is_a?(Array) ? got.size : show(got)} row(s), expected #{step['expect_count']}"
    end
    if step.key?("expect_first") && !same(got.first, step["expect_first"])
      return "first row #{show(got.first)}, expected #{show(step['expect_first'])}"
    end
    if step.key?("expect_last") && !same(got.last, step["expect_last"])
      return "last row #{show(got.last)}, expected #{show(step['expect_last'])}"
    end
  end
  nil
end

def run_case(c)
  client = SoliDB::Client.new(HOST, PORT)
  db = "conformance_ruby_#{c['name']}"
  begin
    client.connect
    client.auth("_system", USER, PASSWORD)
    begin
      client.delete_database(db)
    rescue SoliDB::Error
      # not there yet
    end
    client.create_database(db)
    tx = { id: nil }
    c["steps"].each_with_index do |step, i|
      begin
        got = run_step(client, db, step, tx)
      rescue StandardError => e
        message = e.message.to_s
        next if step.key?("error") && message.downcase.include?(step["error"].downcase)

        why = step.key?("error") ? "error \"#{message}\" does not say \"#{step['error']}\"" : "failed: #{message}"
        return "step #{i + 1} (#{step['op']}): #{why}"
      end
      if step.key?("error")
        return "step #{i + 1} (#{step['op']}): answered #{show(got)}, expected an error saying \"#{step['error']}\""
      end

      why = judge(step, got)
      return "step #{i + 1} (#{step['op']}): #{why}" if why
    end
    nil
  ensure
    begin
      # A transaction left open by a failed case would keep its connection busy.
      client.rollback_transaction(tx[:id]) if tx && tx[:id]
    rescue StandardError
      nil
    end
    begin
      client.delete_database(db)
    rescue StandardError
      # left for the next run to drop
    end
    client.close
  end
end

cases = JSON.parse(File.read(CASES))["cases"]
failed = 0
cases.each do |c|
  why = begin
    run_case(c)
  rescue StandardError => e
    "crashed: #{e.message}"
  end
  if why
    failed += 1
    puts "FAIL #{c['name']}: #{why}"
  else
    puts "ok #{c['name']}"
  end
end
puts "#{cases.size - failed} of #{cases.size} conformance case(s) pass"
exit(failed.zero? ? 0 : 1)
