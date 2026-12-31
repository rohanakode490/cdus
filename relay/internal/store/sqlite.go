package store

import (
	"context"
	"database/sql"
	"fmt"
	"time"

	"cdus-relay/internal/domain"

	_ "modernc.org/sqlite"
)

type SQLiteStore struct {
	db *sql.DB
}

func NewSQLiteStore(dsn string) (*SQLiteStore, error) {
	db, err := sql.Open("sqlite", dsn)
	if err != nil {
		return nil, fmt.Errorf("failed to open database: %w", err)
	}

	// Limit to a single connection to serialize writes
	db.SetMaxOpenConns(1)

	// Enable WAL mode for concurrency
	if _, err := db.Exec("PRAGMA journal_mode=WAL;"); err != nil {
		return nil, fmt.Errorf("failed to enable WAL: %w", err)
	}
	// Enable busy timeout to wait for locks
	if _, err := db.Exec("PRAGMA busy_timeout=5000;"); err != nil {
		return nil, fmt.Errorf("failed to enable busy_timeout: %w", err)
	}

	s := &SQLiteStore{db: db}
	if err := s.init(); err != nil {
		return nil, err
	}

	return s, nil
}

func (s *SQLiteStore) init() error {
	query := `
	CREATE TABLE IF NOT EXISTS devices (
		uuid TEXT PRIMARY KEY,
		public_key TEXT NOT NULL,
		created_at DATETIME NOT NULL
	);
	CREATE TABLE IF NOT EXISTS revocations (
		uuid TEXT PRIMARY KEY,
		revoked_at DATETIME NOT NULL
	);
	CREATE TABLE IF NOT EXISTS approvals (
		uuid TEXT NOT NULL,
		revoker TEXT NOT NULL,
		PRIMARY KEY (uuid, revoker)
	);
	CREATE TABLE IF NOT EXISTS feedback (
		id INTEGER PRIMARY KEY AUTOINCREMENT,
		device_uuid TEXT NOT NULL,
		content TEXT NOT NULL,
		logs TEXT,
		created_at DATETIME NOT NULL
	);
	CREATE TABLE IF NOT EXISTS telemetry (
		id INTEGER PRIMARY KEY AUTOINCREMENT,
		device_uuid TEXT NOT NULL,
		payload TEXT NOT NULL,
		created_at DATETIME NOT NULL
	);
	`
	_, err := s.db.Exec(query)
	return err
}

func (s *SQLiteStore) RegisterDevice(ctx context.Context, device *domain.Device) error {
	query := `INSERT OR REPLACE INTO devices (uuid, public_key, created_at) VALUES (?, ?, ?)`
	_, err := s.db.ExecContext(ctx, query, device.UUID, device.PublicKey, device.CreatedAt)
	return err
}

func (s *SQLiteStore) GetDevice(ctx context.Context, uuid string) (*domain.Device, error) {
	query := `SELECT uuid, public_key, created_at FROM devices WHERE uuid = ?`
	row := s.db.QueryRowContext(ctx, query, uuid)

	var d domain.Device
	if err := row.Scan(&d.UUID, &d.PublicKey, &d.CreatedAt); err != nil {
		if err == sql.ErrNoRows {
			return nil, nil
		}
		return nil, err
	}
	return &d, nil
}

func (s *SQLiteStore) RevokeDevice(ctx context.Context, uuid string) error {
	query := `INSERT OR REPLACE INTO revocations (uuid, revoked_at) VALUES (?, ?)`
	_, err := s.db.ExecContext(ctx, query, uuid, time.Now())
	return err
}

func (s *SQLiteStore) IsDeviceRevoked(ctx context.Context, uuid string) (bool, error) {
	query := `SELECT 1 FROM revocations WHERE uuid = ?`
	var exists int
	err := s.db.QueryRowContext(ctx, query, uuid).Scan(&exists)
	if err == sql.ErrNoRows {
		return false, nil
	}
	return err == nil, err
}

// ApproveRevokers only ever adds: a thief with the device cannot drop the
// owner's approval, and unpairing does not remove one either.
func (s *SQLiteStore) ApproveRevokers(ctx context.Context, uuid string, revokers []string) error {
	for _, revoker := range revokers {
		query := `INSERT OR IGNORE INTO approvals (uuid, revoker) VALUES (?, ?)`
		if _, err := s.db.ExecContext(ctx, query, uuid, revoker); err != nil {
			return err
		}
	}
	return nil
}

func (s *SQLiteStore) CanRevoke(ctx context.Context, target string, requester string) (bool, error) {
	query := `SELECT count(*) FROM approvals WHERE uuid = ? AND revoker = ?`
	var count int
	err := s.db.QueryRowContext(ctx, query, target, requester).Scan(&count)
	return count > 0, err
}

func (s *SQLiteStore) Close() error {
	return s.db.Close()
}

func (s *SQLiteStore) Ping(ctx context.Context) error {
	return s.db.PingContext(ctx)
}

func (s *SQLiteStore) CountDevices(ctx context.Context) (int, error) {
	query := `SELECT COUNT(*) FROM devices`
	var count int
	err := s.db.QueryRowContext(ctx, query).Scan(&count)
	return count, err
}

// Anyone can make a device key, so uploads are capped by row count.
// shortcut: a flood pushes real feedback out; add rate limiting if that happens.
var maxFeedbackRows, maxTelemetryRows = 1000, 10000

func (s *SQLiteStore) keepNewest(ctx context.Context, table string, limit int) error {
	_, err := s.db.ExecContext(ctx,
		"DELETE FROM "+table+" WHERE id <= (SELECT MAX(id) FROM "+table+") - ?", limit)
	return err
}

func (s *SQLiteStore) SaveFeedback(ctx context.Context, deviceUUID string, content string, logs string) error {
	query := `INSERT INTO feedback (device_uuid, content, logs, created_at) VALUES (?, ?, ?, ?)`
	if _, err := s.db.ExecContext(ctx, query, deviceUUID, content, logs, time.Now()); err != nil {
		return err
	}
	return s.keepNewest(ctx, "feedback", maxFeedbackRows)
}

func (s *SQLiteStore) SaveTelemetry(ctx context.Context, deviceUUID string, payload string) error {
	query := `INSERT INTO telemetry (device_uuid, payload, created_at) VALUES (?, ?, ?)`
	if _, err := s.db.ExecContext(ctx, query, deviceUUID, payload, time.Now()); err != nil {
		return err
	}
	return s.keepNewest(ctx, "telemetry", maxTelemetryRows)
}
