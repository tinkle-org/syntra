package syntra

import (
	"io"
	"testing"
)

func TestNotificationWithPriorDrops(t *testing.T) {
	for _, tc := range []struct {
		kind NotificationKind
		err  error
	}{
		{NotificationLoss, nil},
		{NotificationPayload, nil}, // a delivered, zero-length payload
		{NotificationClosed, io.EOF},
	} {
		result := nativeNotificationResult{generation: 7, dropped_count: 2, dropped_bytes: 9}
		if tc.kind == NotificationPayload {
			result.has_data = 1
		}
		n, err := decodeNotification(tc.kind, result)
		if err != tc.err || n.Kind != tc.kind || n.Generation != 7 || n.DroppedCount != 2 || n.DroppedBytes != 9 {
			t.Errorf("kind %d: got %+v, %v; want error %v and unchanged counters", tc.kind, n, err, tc.err)
		}
		if (n.Payload != nil) != (tc.kind == NotificationPayload) || len(n.Payload) != 0 {
			t.Errorf("kind %d: unexpected payload %#v", tc.kind, n.Payload)
		}
	}
}
