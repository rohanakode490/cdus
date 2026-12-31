package store

import (
	"context"
	"os"
	"path/filepath"
	"strconv"
	"testing"
	"time"

	"cdus-relay/internal/domain"
)

func TestSQLiteStore(t *testing.T) {
	dbPath := "test.db"
	defer os.Remove(dbPath)

	s, err := NewSQLiteStore(dbPath)
	if err != nil {
		t.Fatalf("failed to create store: %v", err)
	}
	defer s.Close()

	ctx := context.Background()

	// Test Ping
	if err := s.Ping(ctx); err != nil {
		t.Errorf("expected ping to succeed, got %v", err)
	}

	// Test Register
	device := &domain.Device{
		UUID:      "device-1",
		PublicKey: "key-1",
		CreatedAt: time.Now(),
	}
	if err := s.RegisterDevice(ctx, device); err != nil {
		t.Errorf("failed to register device: %v", err)
	}

	// Test Get
	got, err := s.GetDevice(ctx, "device-1")
	if err != nil {
		t.Errorf("failed to get device: %v", err)
	}
	if got == nil || got.UUID != "device-1" {
		t.Errorf("expected device-1, got %v", got)
	}

	// Test Get Non-existent
	got, err = s.GetDevice(ctx, "non-existent")
	if err != nil {
		t.Errorf("failed to get non-existent device: %v", err)
	}
	if got != nil {
		t.Errorf("expected nil for non-existent device, got %v", got)
	}

	// Test Revocation
	revoked, err := s.IsDeviceRevoked(ctx, "device-1")
	if err != nil {
		t.Errorf("failed to check revocation: %v", err)
	}
	if revoked {
		t.Error("expected device-1 to NOT be revoked")
	}

	if err := s.RevokeDevice(ctx, "device-1"); err != nil {
		t.Errorf("failed to revoke device: %v", err)
	}

	revoked, err = s.IsDeviceRevoked(ctx, "device-1")
	if err != nil {
		t.Errorf("failed to check revocation after revoke: %v", err)
	}
	if !revoked {
		t.Error("expected device-1 to be revoked")
	}

	// Test SaveFeedback
	if err := s.SaveFeedback(ctx, "device-1", "this is feedback content", "some anonymized logs"); err != nil {
		t.Errorf("failed to save feedback: %v", err)
	}

	// Test SaveTelemetry
	if err := s.SaveTelemetry(ctx, "device-1", `{"crashes": 0, "sync_events": 12}`); err != nil {
		t.Errorf("failed to save telemetry: %v", err)
	}
}

func TestUploadsDoNotGrowForever(t *testing.T) {
	s, err := NewSQLiteStore(filepath.Join(t.TempDir(), "relay.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	defer func(f, m int) { maxFeedbackRows, maxTelemetryRows = f, m }(maxFeedbackRows, maxTelemetryRows)
	maxFeedbackRows, maxTelemetryRows = 3, 3

	ctx := context.Background()
	for i := range 5 {
		if err := s.SaveFeedback(ctx, "d", strconv.Itoa(i), ""); err != nil {
			t.Fatal(err)
		}
		if err := s.SaveTelemetry(ctx, "d", strconv.Itoa(i)); err != nil {
			t.Fatal(err)
		}
	}

	for table, column := range map[string]string{"feedback": "content", "telemetry": "payload"} {
		var count int
		var oldest string
		row := s.db.QueryRow("SELECT COUNT(*), MIN(" + column + ") FROM " + table)
		if err := row.Scan(&count, &oldest); err != nil {
			t.Fatal(err)
		}
		if count != 3 || oldest != "2" {
			t.Errorf("%s: kept %d rows from %q, want the newest 3", table, count, oldest)
		}
	}
}
