package tests

// The shared conformance cases (../../conformance/cases.json, card #1233),
// replayed through this SDK. One line per case, then a summary; the test
// fails (go test exits 1) when a case fails.
//
//	SOLIDB_PORT=6745 go test -v -count=1 -run '^TestConformance$' ./tests/

import (
	"encoding/json"
	"fmt"
	"math/big"
	"os"
	"reflect"
	"strconv"
	"strings"
	"testing"

	"github.com/solisoft/solidb-go-client/solidb"
)

type conformanceStep map[string]interface{}

type conformanceCase struct {
	Name  string            `json:"name"`
	Steps []conformanceStep `json:"steps"`
}

// readCases keeps every number as a json.Number, so integers past 2^53 stay
// exact until they are converted for the wire.
func readCases(path string) ([]conformanceCase, error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer f.Close()
	dec := json.NewDecoder(f)
	dec.UseNumber()
	var file struct {
		Cases []conformanceCase `json:"cases"`
	}
	if err := dec.Decode(&file); err != nil {
		return nil, err
	}
	return file.Cases, nil
}

// native turns the case's json.Numbers into Go numbers for the SDK: int64,
// uint64 past int64, float64 otherwise.
func native(v interface{}) interface{} {
	switch x := v.(type) {
	case json.Number:
		if i, err := strconv.ParseInt(string(x), 10, 64); err == nil {
			return i
		}
		if u, err := strconv.ParseUint(string(x), 10, 64); err == nil {
			return u
		}
		f, _ := strconv.ParseFloat(string(x), 64)
		return f
	case []interface{}:
		out := make([]interface{}, len(x))
		for i, e := range x {
			out[i] = native(e)
		}
		return out
	case map[string]interface{}:
		out := make(map[string]interface{}, len(x))
		for k, e := range x {
			out[k] = native(e)
		}
		return out
	}
	return v
}

// rat reads any number exactly; ok is false for a non-number.
func rat(v interface{}) (*big.Rat, bool) {
	var text string
	switch x := v.(type) {
	case json.Number:
		text = string(x)
	case int, int8, int16, int32, int64, uint, uint8, uint16, uint32, uint64:
		text = fmt.Sprint(x)
	case float32:
		text = strconv.FormatFloat(float64(x), 'g', -1, 32)
	case float64:
		text = strconv.FormatFloat(x, 'g', -1, 64)
	default:
		return nil, false
	}
	r, ok := new(big.Rat).SetString(text)
	return r, ok
}

// same compares by value: numbers whatever their Go type, lists in order,
// objects by their keys.
func same(a, b interface{}) bool {
	if ra, ok := rat(a); ok {
		rb, ok := rat(b)
		if !ok {
			return false
		}
		if ra.IsInt() && rb.IsInt() {
			return ra.Cmp(rb) == 0 // exact, past 2^53 too
		}
		fa, _ := ra.Float64()
		fb, _ := rb.Float64()
		return fa == fb // a fraction compares as a double, as in every SDK
	}
	if _, ok := rat(b); ok {
		return false
	}
	la, aList := a.([]interface{})
	lb, bList := b.([]interface{})
	if aList || bList {
		if !aList || !bList || len(la) != len(lb) {
			return false
		}
		for i := range la {
			if !same(la[i], lb[i]) {
				return false
			}
		}
		return true
	}
	ma, aMap := asMap(a)
	mb, bMap := asMap(b)
	if aMap || bMap {
		if !aMap || !bMap || len(ma) != len(mb) {
			return false
		}
		for k, v := range ma {
			w, ok := mb[k]
			if !ok || !same(v, w) {
				return false
			}
		}
		return true
	}
	return reflect.DeepEqual(a, b)
}

func asMap(v interface{}) (map[string]interface{}, bool) {
	switch m := v.(type) {
	case map[string]interface{}:
		return m, m != nil
	case conformanceStep:
		return m, m != nil
	}
	return nil, false
}

// contains: every field of expected is in got, with the same value.
func contains(got, expected interface{}) bool {
	g, ok := asMap(got)
	if !ok {
		return false
	}
	e, _ := asMap(expected)
	for k, v := range e {
		w, ok := g[k]
		if !ok || !same(w, v) {
			return false
		}
	}
	return true
}

func show(v interface{}) string {
	b, err := json.Marshal(v)
	if err != nil {
		return fmt.Sprintf("%v", v)
	}
	return string(b)
}

func str(step conformanceStep, field string) string {
	s, _ := step[field].(string)
	return s
}

type conformanceRun struct {
	host     string
	port     int
	client   *solidb.Client
	db       string
	tx       interface{}
	hasTx    bool
	user     string
	password string
}

func (r *conformanceRun) step(step conformanceStep) (interface{}, error) {
	c := r.client
	switch str(step, "op") {
	case "create_collection":
		return nil, c.CreateCollection(r.db, str(step, "collection"), nil)
	case "insert":
		return c.Insert(r.db, str(step, "collection"), native(step["doc"]), nil)
	case "get":
		return c.Get(r.db, str(step, "collection"), str(step, "key"))
	case "update":
		return nil, c.Update(r.db, str(step, "collection"), str(step, "key"), native(step["doc"]), true)
	case "delete":
		return nil, c.Delete(r.db, str(step, "collection"), str(step, "key"))
	case "query":
		var bind map[string]interface{}
		if b, ok := step["bind_vars"].(map[string]interface{}); ok {
			bind = native(b).(map[string]interface{})
		}
		return c.Query(r.db, str(step, "sdbql"), bind)
	case "create_index":
		unique, _ := step["unique"].(bool)
		return c.SendCommand("create_index", map[string]interface{}{
			"database":   r.db,
			"collection": str(step, "collection"),
			"name":       str(step, "name"),
			"fields":     native(step["fields"]),
			"unique":     unique,
		})
	case "begin":
		tx, err := c.BeginTransaction(r.db, nil)
		if err == nil {
			r.tx, r.hasTx = tx, true
		}
		return nil, err
	case "commit":
		r.hasTx = false
		return nil, c.CommitTransaction(r.tx)
	case "rollback":
		r.hasTx = false
		return nil, c.RollbackTransaction(r.tx)
	case "auth":
		other := solidb.NewClient(r.host, r.port)
		if err := other.Connect(); err != nil {
			return nil, err
		}
		defer other.Close()
		return nil, other.Auth("_system", str(step, "user"), str(step, "password"))
	}
	return nil, fmt.Errorf("unknown op %q", str(step, "op"))
}

// judge says why got does not answer step, or "".
func judge(step conformanceStep, got interface{}) string {
	if exp, ok := step["expect"]; ok && !contains(got, exp) {
		return fmt.Sprintf("got %s, expected at least %s", show(got), show(exp))
	}
	if exp, ok := step["expect_rows"]; ok && !same(got, exp) {
		return fmt.Sprintf("got rows %s, expected %s", show(got), show(exp))
	}
	if exp, ok := step["expect_count"]; ok {
		rows, isList := got.([]interface{})
		if !isList || !same(len(rows), exp) {
			if isList {
				return fmt.Sprintf("got %d row(s), expected %v", len(rows), exp)
			}
			return fmt.Sprintf("got %s, expected %v row(s)", show(got), exp)
		}
		if first, ok := step["expect_first"]; ok && (len(rows) == 0 || !same(rows[0], first)) {
			return fmt.Sprintf("first row %s, expected %s", show(rows[0]), show(first))
		}
		if last, ok := step["expect_last"]; ok && len(rows) > 0 && !same(rows[len(rows)-1], last) {
			return fmt.Sprintf("last row %s, expected %s", show(rows[len(rows)-1]), show(last))
		}
	}
	return ""
}

func (r *conformanceRun) runCase(c conformanceCase) string {
	r.client = solidb.NewClient(r.host, r.port)
	r.db = "conformance_go_" + c.Name
	r.tx, r.hasTx = nil, false
	if err := r.client.Connect(); err != nil {
		return "connect: " + err.Error()
	}
	defer r.client.Close()
	if err := r.client.Auth("_system", r.user, r.password); err != nil {
		return "auth: " + err.Error()
	}
	defer func() {
		if r.hasTx {
			_ = r.client.RollbackTransaction(r.tx)
		}
		_ = r.client.DeleteDatabase(r.db) // else left for the next run to drop
	}()
	_ = r.client.DeleteDatabase(r.db) // not there yet
	if err := r.client.CreateDatabase(r.db); err != nil {
		return "create database: " + err.Error()
	}
	for i, step := range c.Steps {
		op := str(step, "op")
		want, wantsError := step["error"].(string)
		got, err := r.step(step)
		if err != nil {
			msg := err.Error()
			if wantsError && strings.Contains(strings.ToLower(msg), strings.ToLower(want)) {
				continue
			}
			if wantsError {
				return fmt.Sprintf("step %d (%s): error %q does not say %q", i+1, op, msg, want)
			}
			return fmt.Sprintf("step %d (%s): failed: %s", i+1, op, msg)
		}
		if wantsError {
			return fmt.Sprintf("step %d (%s): answered %s, expected an error saying %q", i+1, op, show(got), want)
		}
		if why := judge(step, got); why != "" {
			return fmt.Sprintf("step %d (%s): %s", i+1, op, why)
		}
	}
	return ""
}

func TestConformance(t *testing.T) {
	port, err := strconv.Atoi(env("SOLIDB_PORT", "6745"))
	if err != nil {
		t.Fatalf("SOLIDB_PORT: %v", err)
	}
	cases, err := readCases(env("SOLIDB_CASES", "../../conformance/cases.json"))
	if err != nil {
		t.Fatalf("reading the cases: %v", err)
	}
	r := &conformanceRun{
		host:     env("SOLIDB_HOST", "127.0.0.1"),
		port:     port,
		user:     env("SOLIDB_USER", "admin"),
		password: env("SOLIDB_PASSWORD", "admin"),
	}
	failed := 0
	for _, c := range cases {
		why := func() (why string) {
			defer func() {
				if p := recover(); p != nil {
					why = fmt.Sprintf("crashed: %v", p)
				}
			}()
			return r.runCase(c)
		}()
		if why != "" {
			failed++
			fmt.Printf("FAIL %s: %s\n", c.Name, why)
		} else {
			fmt.Printf("ok %s\n", c.Name)
		}
	}
	fmt.Printf("%d of %d conformance case(s) pass\n", len(cases)-failed, len(cases))
	if failed > 0 {
		t.Fail()
	}
}
