package stratadb

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"errors"
	"net"
	"os"
	"strings"
	"testing"
	"time"
)

// What the client makes of a refusal. Run by
// apps/stratadb-server/tests/clients.rs against a server that allows one
// connection per client address.
func TestRefusals(t *testing.T) {
	url, token := os.Getenv("STRATADB_REFUSED_URL"), os.Getenv("STRATADB_TOKEN")
	if url == "" || token == "" {
		t.Skip("STRATADB_REFUSED_URL/STRATADB_TOKEN not set")
	}
	ctx := context.Background()
	// Several MB after compression: the server answers long before it has them.
	batch := make([]map[string]interface{}, 1000)
	for i := range batch {
		b := make([]byte, 4096)
		_, _ = rand.Read(b)
		batch[i] = map[string]interface{}{"body": hex.EncodeToString(b)}
	}
	attempts := 0
	bad, err := New(Config{Endpoint: url, Token: "sdb_bad",
		OnAttempt: func(string, int, int, time.Duration) { attempts++ }})
	if err != nil {
		t.Fatal(err)
	}
	_, err = bad.Ingest(ctx, batch)
	var refused *ServerError
	if !errors.As(err, &refused) || refused.Status != 401 || refused.Kind != "unauthenticated" || attempts != 1 {
		t.Fatalf("%v after %d attempts", err, attempts)
	}

	// The only connection is taken for a while.
	var held net.Conn
	for {
		if held, err = net.Dial("tcp", strings.TrimPrefix(url, "http://")); err != nil {
			t.Fatal(err)
		}
		// Closed at once while the connection before still counts.
		_ = held.SetReadDeadline(time.Now().Add(200 * time.Millisecond))
		if _, err = held.Read(make([]byte, 1)); errors.Is(err, os.ErrDeadlineExceeded) {
			break
		}
	}
	time.AfterFunc(time.Second, func() { _ = held.Close() })
	c, err := New(Config{Endpoint: url, Token: token, MaxRetries: 20, MaxBackoff: 300 * time.Millisecond})
	if err != nil {
		t.Fatal(err)
	}
	r, err := c.Ingest(ctx, []map[string]interface{}{{"body": "x"}})
	if err != nil || r.Accepted != 1 || r.Attempts < 2 {
		t.Fatalf("%+v %v", r, err)
	}
	t.Log("refused: ok")
}
