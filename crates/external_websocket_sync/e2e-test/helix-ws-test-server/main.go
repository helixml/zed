// helix-ws-test-server is a standalone WebSocket server for E2E testing of the
// Zed <-> Helix sync protocol. It runs the REAL production HelixAPIServer handlers
// with an in-memory store, so the same message processing code runs in both
// tests and production.
//
// The server runs multiple "rounds", one per agent type (zed-agent, claude, etc.).
// Each round executes the same 18 test phases:
//
//	Phase 1: Basic thread creation (new chat_message, no thread ID)
//	Phase 2: Follow-up on existing thread (same thread ID)
//	Phase 3: New thread (simulates context exhaustion -> new thread)
//	Phase 4: Follow-up to non-visible thread (Thread A while Thread B is active)
//	Phase 5: Simulate user input (Zed -> Helix sync direction)
//	Phase 6: Query UI state (verify Zed reports active thread)
//	Phase 7: Open thread + follow-up (open_thread command then chat_message)
//	Phase 8: Mid-stream interrupt (send follow-up while previous response is streaming)
//	Phase 9: Rapid 3-turn cancel (chat_message, then simulate_user_input interrupt, then chat_message)
//	Phase 10: User-created thread (inject user_created_thread, verify a session is created for it)
//	Phase 11: Spectask routing (set SpecTaskID on threads, verify FindConnectedSessionForSpecTask picks most recent)
//	Phase 12: Reconnect test (kill Zed, wait for reconnection, send message to existing thread, verify delivery)
//	Phase 13: Helix-initiated cancel (send chat_message, then cancel_current_turn, verify turn_cancelled with status cancelled)
//	Phase 14: Cancel no-op (send cancel_current_turn with bogus request_id, verify turn_cancelled with status noop)
//	Phase 15: Streaming patches arrive incrementally (long-form prose response — assert message_added events
//	          arrive throughout the response, not bunched at the end. Catches the regression where Zed's
//	          streaming-reveal task drains text into the markdown entity without re-emitting EntryUpdated,
//	          so external_websocket_sync only sees stale snapshots until message_completed.)
//	Phase 16: Production queue busy-defer (enqueue interrupt=false while busy; held, then delivered when idle)
//	Phase 17: Production queue interrupt (enqueue interrupt=true while busy; cancels the turn, then delivered)
//	Phase 18: Production queue steer (enqueue steer=true while busy; delivered mid-turn without cancelling
//	          when the agent reports steering support, else held like a queued prompt)
//
// Smoke mode (E2E_SMOKE=1) replaces the phase chain above with a single phase:
// the agent is asked to read a file holding a magic number and echo it back. It
// proves the whole path end-to-end — WebSocket sync, agent turn, agent tool
// call, streamed response, and interaction completion. A local deterministic
// model drives the native Zed agent so CI does not depend on an external model.
//
// Plan mode (E2E_PLAN=1) uses a deterministic ACP agent for two turns. The
// first publishes a plan and the second publishes no plan. It verifies that a
// new turn emits an empty plan snapshot and does not persist the prior turn's
// steps in the new interaction.
//
// Exit codes: 0 = all tests passed, 1 = test failure
package main

import (
	"context"
	"encoding/json"
	"fmt"
	"log"
	"net"
	"net/http"
	"os"
	"os/exec"
	"slices"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/helixml/helix/api/pkg/pubsub"
	"github.com/helixml/helix/api/pkg/server"
	"github.com/helixml/helix/api/pkg/store/memorystore"
	"github.com/helixml/helix/api/pkg/types"
)

// roundState holds per-agent-round state that gets reset between rounds.
type roundState struct {
	agentName string

	// Track thread IDs from thread_created events
	threadIDs []string

	// Track all sync events for validation
	events []types.SyncMessage

	// Track completions per thread
	completions map[string][]string // threadID -> list of request_ids

	// Track UI state responses (from query_ui_state)
	uiStateResponses       []types.SyncMessage
	phase7ExpectedThreadID string
	phase7ChatSent         bool

	phase1SlowMCPToolCalled bool

	// Phase 8: mid-stream interrupt state
	phase8ThreadID      string // thread ID created in phase 8
	phase8InterruptSent bool   // whether we have already sent the interrupt
	phase8Completions   int    // number of message_completed events received for phase 8 thread

	// Phase 9: rapid 3-turn cancel state
	phase9ThreadID    string // thread ID (reuses phase 8's thread)
	phase9RapidSent   bool   // whether the rapid sequence has been sent
	phase9Completions int    // number of message_completed events for phase 9

	// Phase 10: user-created thread (multi-thread sync)
	phase10NewThreadID      string // synthetic thread ID injected via ProcessSyncEvent
	phase10WorkSessionFound bool   // whether the work session was created

	// Phase 11: spectask routing (verifies findConnectedSessionForSpecTask
	// picks the most recently active session)
	phase11RoutedSessionID  string // which session the routing picked
	phase11ExpectedThreadID string // which thread we expect the message to land on
	phase11Completed        bool   // whether the routed message completed

	// Phase 12: reconnect test (kill Zed, reconnect, verify message delivery)
	phase12Completed bool // whether the reconnected message completed
	phase12OpenSent  bool
	phase12ChatSent  bool

	// Phase 13: Helix-initiated cancel via cancel_current_turn
	phase13ThreadID      string // thread ID for the long-running turn
	phase13CancelSent    bool   // whether cancel_current_turn has been sent
	phase13TurnCancelled bool   // whether turn_cancelled event was received
	phase13CancelStatus  string // status from turn_cancelled ("cancelled" or "noop")

	// Phase 14: cancel no-op (request_id not found)
	phase14TurnCancelled bool   // whether turn_cancelled event was received
	phase14CancelStatus  string // status from turn_cancelled (expected "noop")

	// Phase 15: streaming-cadence regression test
	phase15ThreadID    string             // thread ID created in phase 15
	phase15CompletedAt time.Time          // when message_completed arrived
	phase15Adds        []phase15AddSample // per message_added: timestamp + content length
	phase15FinalLen    int                // length of the final assistant content

	// Draft-emit check: regression for the speculative-draft `user_created_thread`
	// emit. Pre-Fix-1a (helixml/zed PR #56), every Zed startup fired a
	// spontaneous `user_created_thread` for the agent panel's
	// `activate_draft` ConversationView — see
	// https://github.com/helixml/helix/blob/main/design/2026-05-13-mcp-cache-contention-and-duplicate-claude-spawn.md
	// for the full diagnosis. Post-fix, no spontaneous emit should arrive
	// because emission is deferred until the user actually sends a message
	// in the draft. We assert spontaneousUserCreatedThreadCount == 0 at
	// the end of each round; Phase 10's own ProcessSyncEvent injection
	// fires the same syncEventHook, so the user_created_thread case
	// filters Phase 10's synthetic ID out of this counter explicitly.
	spontaneousUserCreatedThreadCount int
	spontaneousUserCreatedThreadIDs   []string

	// Phases 16/17: PRODUCTION queue path (session-scoped prompt queue) against
	// a live Zed. Unlike the other phases (which drive the low-level
	// SendChatMessage primitive), these exercise EnqueueQueuedPrompt →
	// processPendingPromptsForSession → processPromptQueue / processInterruptPrompt
	// → sendQueuedPromptToSession — the path all production agent sends now use.
	// Queue prompts get generated request_ids (not "req-phaseN-"), so these
	// phases are driven by store and stream waits, not the completion switch.
	queueThreadID string // established thread the queue phases reuse
	// streamingRequests holds the request ids that have streamed agent output
	// (isAgentOutput). The store cannot answer "is this turn streaming?":
	// production buffers streamed content in memory and flushes it at
	// message_completed.
	streamingRequests map[string]bool
	// advancedPhases holds the phases whose success has been claimed
	// (claimAdvanceLocked). Per round, because phase numbers repeat each round.
	advancedPhases     map[int]bool
	phase16Deferred    bool     // interrupt=false was HELD while busy (no concurrent interaction)
	phase16Delivered   bool     // the deferred message was delivered as the next turn once idle
	phase17Interrupted bool     // interrupt=true cancelled the running turn (interaction went interrupted)
	phase17Delivered   bool     // the interrupt message was delivered
	phase18Checked     bool     // phase 18 ran to its assertions
	phase18Failures    []string // phase 18 assertion failures
}

// phase15AddSample records a single message_added event tied to phase 15's
// assistant turn — used to assert streaming patches arrive throughout the
// response and not in a single burst at the end.
type phase15AddSample struct {
	ts         time.Time
	contentLen int
}

func hasIntermediatePhase15Content(samples []phase15AddSample, finalLen int) bool {
	for _, sample := range samples {
		if sample.contentLen > 0 && sample.contentLen < finalLen {
			return true
		}
	}
	return false
}

type responseEntryKey struct {
	messageID string
	content   string
}

func responseEntryLeak(previous map[responseEntryKey]string, messageID, content string) (string, bool) {
	owner, leaked := previous[responseEntryKey{messageID: messageID, content: content}]
	return owner, leaked
}

func newRoundState(agentName string) *roundState {
	return &roundState{
		agentName:         agentName,
		completions:       make(map[string][]string),
		streamingRequests: make(map[string]bool),
		advancedPhases:    make(map[int]bool),
	}
}

// stampRoundAgentOnSeedSession makes the seed session declare which agent the
// current round is exercising.
//
// Why this is needed: for a thread already in contextMappings, sendChatMessage
// deliberately uses the PRODUCTION send path (srv.SendChatMessage), which
// ignores the agentName the harness passes and instead derives it via
// getAgentNameForSession(). That reads session.Metadata.ZedAgentName and
// otherwise falls back to "zed-agent" — and websocket_external_agent_sync.go
// then PERSISTS that fallback back onto the session. In production the fallback
// never fires, because the value resolves from the spec task's app
// code_agent_runtime; the E2E has no such app, so every session was being
// stamped "zed-agent" regardless of round.
//
// The visible symptom was claude-round traffic on the wire carrying
// mismatched identity:
//
//	{"agent_name":"zed-agent", "request_id":"req-phase9-queue-claude"}
//
// Sessions created during a round inherit ZedAgentName from the originating
// session, so stamping the seed session at round start propagates the correct
// value to the whole round and makes the harness faithful to production.
func (d *testDriver) stampRoundAgentOnSeedSession(agentName string) {
	sessionID := os.Getenv("HELIX_SESSION_ID")
	if sessionID == "" {
		sessionID = "ses_e2e-test-session-001"
	}
	ctx := context.Background()
	sess, err := d.store.GetSession(ctx, sessionID)
	if err != nil {
		d.abort("could not stamp round agent %s on seed session %s: %v", agentName, sessionID, err)
	}
	sess.Metadata.ZedAgentName = agentName
	if _, err := d.store.UpdateSession(ctx, *sess); err != nil {
		d.abort("could not persist ZedAgentName=%s on seed session %s: %v", agentName, sessionID, err)
	}
	log.Printf("[%s] Seed session %s stamped ZedAgentName=%s", agentName, sessionID, agentName)
}

// ownsThread reports whether a Zed thread was created in this round. Every
// phase's thread (including the phase 8/13/15/16 captures) is appended to
// threadIDs by the thread_created handler before it is captured.
func (r *roundState) ownsThread(threadID string) bool {
	return slices.Contains(r.threadIDs, threadID)
}

// reqID returns a round-namespaced request ID for validation uniqueness.
func (r *roundState) reqID(phase string) string {
	return fmt.Sprintf("req-%s-%s", phase, r.agentName)
}

type testDriver struct {
	mu sync.Mutex

	srv   *server.HelixAPIServer
	store *memorystore.MemoryStore

	phase   int
	done    chan struct{}
	agentID string // agent connection ID (discovered at runtime)

	// Multi-agent round management
	agentRounds     []string // agent names to test (e.g., ["zed-agent", "claude"])
	currentRoundIdx int
	round           *roundState // current round state

	// Collected round results for final summary
	roundResults []roundResult

	// Monotonic counter, incremented on every round transition, so a phase
	// timeout armed in one round cannot fire in the next.
	roundGeneration int

	// storeChanged is signalled after every processed sync event; store waits
	// re-check on it instead of polling. Buffered(1): one pending wake-up is
	// enough, since a waiter re-reads the whole store.
	storeChanged chan struct{}
}

type roundResult struct {
	agentName string
	passed    bool
	errors    []string
}

func newTestDriver(srv *server.HelixAPIServer, store *memorystore.MemoryStore, agents []string) *testDriver {
	return &testDriver{
		srv:          srv,
		store:        store,
		done:         make(chan struct{}),
		storeChanged: make(chan struct{}, 1),
		agentRounds:  agents,
		round:        newRoundState(agents[0]),
	}
}

// syncEventCallback is called by the production handler after every sync event,
// once the event's store writes are done.
func (d *testDriver) syncEventCallback(sessionID string, syncMsg *types.SyncMessage) {
	d.handleSyncEvent(syncMsg)
	select {
	case d.storeChanged <- struct{}{}:
	default:
	}
}

func (d *testDriver) handleSyncEvent(syncMsg *types.SyncMessage) {
	d.mu.Lock()
	d.round.events = append(d.round.events, *syncMsg)

	switch syncMsg.EventType {
	case "agent_ready":
		threadID, _ := syncMsg.Data["thread_id"].(string)
		if d.phase == 0 {
			d.phase = 1
			d.mu.Unlock()
			log.Printf("\n##################################################")
			log.Printf("  ROUND %d/%d: Agent = %s", d.currentRoundIdx+1, len(d.agentRounds), d.round.agentName)
			log.Printf("##################################################")
			d.stampRoundAgentOnSeedSession(d.round.agentName)
			d.startRound()
			return
		}
		if d.phase == 7 && !d.round.phase7ChatSent && threadID == d.round.phase7ExpectedThreadID {
			d.round.phase7ChatSent = true
			agentName := d.round.agentName
			requestID := d.round.reqID("phase7")
			d.mu.Unlock()
			log.Printf("[%s] Phase 7: open_thread ready for Thread B (%s); sending follow-up", agentName, truncate(threadID, 16))
			d.sendChatMessage("What is 8 + 8? Reply with just the number.", requestID, agentName, threadID)
			return
		}
		if d.phase == 12 && !d.round.phase12OpenSent {
			d.round.phase12OpenSent = true
			agentName := d.round.agentName
			if len(d.round.threadIDs) == 0 {
				d.mu.Unlock()
				d.abort("no thread IDs available to reopen after reconnect")
				return
			}
			threadID := d.round.threadIDs[0]
			d.mu.Unlock()
			log.Printf("[%s] Phase 12: Agent ready after reconnect; opening Thread A (%s)", agentName, truncate(threadID, 16))
			d.sendOpenThread(threadID, agentName)
			return
		}
		if d.phase == 12 && d.round.phase12OpenSent && !d.round.phase12ChatSent && len(d.round.threadIDs) > 0 && threadID == d.round.threadIDs[0] {
			d.round.phase12ChatSent = true
			agentName := d.round.agentName
			requestID := d.round.reqID("phase12")
			d.mu.Unlock()
			log.Printf("[%s] Phase 12: open_thread ready for Thread A (%s); sending follow-up", agentName, truncate(threadID, 16))
			d.sendChatMessage("What is 12 + 12? Reply with just the number.", requestID, agentName, threadID)
			return
		}

	case "thread_created":
		acpThreadID, _ := syncMsg.Data["acp_thread_id"].(string)
		if acpThreadID == "" {
			acpThreadID, _ = syncMsg.Data["context_id"].(string)
		}
		if acpThreadID != "" {
			d.round.threadIDs = append(d.round.threadIDs, acpThreadID)
			log.Printf("[%s] Thread #%d: %s (event=%s)", d.round.agentName, len(d.round.threadIDs), syncMsg.EventType, truncate(acpThreadID, 16))
			// Capture the thread created for phase 8 so we can send the interrupt to it.
			if d.phase == 8 && d.round.phase8ThreadID == "" {
				d.round.phase8ThreadID = acpThreadID
				log.Printf("[%s] Phase 8: Captured thread ID: %s", d.round.agentName, truncate(acpThreadID, 16))
			}
			// Capture the thread created for phase 13 (Helix-initiated cancel).
			if d.phase == 13 && d.round.phase13ThreadID == "" {
				d.round.phase13ThreadID = acpThreadID
				log.Printf("[%s] Phase 13: Captured thread ID: %s", d.round.agentName, truncate(acpThreadID, 16))
			}
			// Capture the thread created for phase 15 (streaming-cadence test).
			if d.phase == 15 && d.round.phase15ThreadID == "" {
				d.round.phase15ThreadID = acpThreadID
				log.Printf("[%s] Phase 15: Captured thread ID: %s", d.round.agentName, truncate(acpThreadID, 16))
			}
			// Capture the thread created for phase 16 (production queue path).
			if d.phase == 16 && d.round.queueThreadID == "" {
				d.round.queueThreadID = acpThreadID
				log.Printf("[%s] Phase 16: Captured thread ID: %s", d.round.agentName, truncate(acpThreadID, 16))
			}
		}

	case "user_created_thread":
		// Spontaneous threads created by Zed (e.g. on startup). The production
		// handler creates a child session for these, but they are NOT used for
		// test phase follow-ups — only thread_created from chat_message responses
		// go into threadIDs. Phase 10 tests user_created_thread separately via
		// ProcessSyncEvent injection.
		acpThreadID, _ := syncMsg.Data["acp_thread_id"].(string)
		if acpThreadID != "" {
			// Phase 10's own injection goes through ProcessSyncEvent, which
			// fires the same syncEventHook as real WebSocket-delivered events
			// — so we have to filter it out by ID here. The synthetic format
			// (`user-thread-{agent}-{nanos}`, see runPhase10) is generated
			// only by the test driver, never by Zed (which uses ACP UUIDs),
			// so this exclusion cannot mask a real Zed regression.
			if acpThreadID == d.round.phase10NewThreadID {
				log.Printf("[%s] Phase 10 injected user_created_thread: %s (excluded from the draft-emit counter)", d.round.agentName, truncate(acpThreadID, 16))
				break
			}
			log.Printf("[%s] Spontaneous user_created_thread: %s (not tracked for phases)", d.round.agentName, truncate(acpThreadID, 16))
			// Count these for the draft-emit check
			// assertion. Post-Fix-1a there should be zero of these per
			// round — emission is deferred until the user actually
			// sends in the draft thread, which never happens in our
			// test sequence (we drive the threads via chat_message
			// instead). See `spontaneousUserCreatedThreadCount` doc.
			d.round.spontaneousUserCreatedThreadCount++
			d.round.spontaneousUserCreatedThreadIDs = append(
				d.round.spontaneousUserCreatedThreadIDs, acpThreadID,
			)
		}

	case "message_added":
		if isCompletedSlowMCPToolCall(syncMsg.Data, d.round.reqID("phase1")) {
			d.round.phase1SlowMCPToolCalled = true
		}

		// Ignore message_added events for threads from previous rounds.
		// Check if the thread ID belongs to the current round's tracked threads.
		addedThreadID, _ := syncMsg.Data["acp_thread_id"].(string)
		if !d.round.ownsThread(addedThreadID) && addedThreadID != "" {
			d.mu.Unlock()
			return // silently ignore stale events
		}

		if isAgentOutput(syncMsg.Data) {
			if requestID, _ := syncMsg.Data["request_id"].(string); requestID != "" {
				d.round.streamingRequests[requestID] = true
			}
		}

		// Phase 15: record (timestamp, content_length) for every assistant
		// message_added event on the phase 15 thread. The validator asserts
		// these arrive throughout the streaming response, not bunched at the
		// end. Catches regressions where text drained from
		// streaming_text_buffer.pending into the markdown entity isn't seen
		// by external_websocket_sync until the next chunk arrives.
		if d.phase == 15 && addedThreadID != "" && addedThreadID == d.round.phase15ThreadID {
			role, _ := syncMsg.Data["role"].(string)
			if role == "assistant" {
				content, _ := syncMsg.Data["content"].(string)
				d.round.phase15Adds = append(d.round.phase15Adds, phase15AddSample{
					ts:         time.Now(),
					contentLen: len(content),
				})
			}
		}

		// Phase 8: send an interrupt on the first assistant event for the phase 8
		// thread, while the initial turn is still active.
		if d.phase == 8 && !d.round.phase8InterruptSent {
			threadID, _ := syncMsg.Data["acp_thread_id"].(string)
			if isAgentOutput(syncMsg.Data) && threadID == d.round.phase8ThreadID {
				d.round.phase8InterruptSent = true
				agentName := d.round.agentName
				requestID := d.round.reqID("phase8-interrupt")
				d.mu.Unlock()
				log.Printf("[%s] Phase 8: First assistant event arrived, sending interrupt to %s", agentName, truncate(threadID, 16))
				routedSessionID, ok := d.srv.ContextMappings()[threadID]
				if !ok {
					d.abort("interrupt %s: no session mapping for thread %s", requestID, threadID)
				}
				if err := d.srv.SendChatMessageWithInterrupt(routedSessionID, "Actually just say 'hello'.", requestID, true); err != nil {
					d.abort("interrupt %s failed for session %s: %v", requestID, routedSessionID, err)
				}
				return
			}
		}

		// Phase 13: send cancel_current_turn as soon as the first assistant token arrives.
		// This tests the Helix-initiated cancel flow via the cancel_current_turn command.
		if d.phase == 13 && !d.round.phase13CancelSent {
			threadID, _ := syncMsg.Data["acp_thread_id"].(string)
			if isAgentOutput(syncMsg.Data) && threadID == d.round.phase13ThreadID {
				d.round.phase13CancelSent = true
				agentName := d.round.agentName
				reqID := d.round.reqID("phase13")
				d.mu.Unlock()
				log.Printf("[%s] Phase 13: First assistant token arrived, sending cancel_current_turn for req=%s", agentName, reqID)
				d.sendCancelCurrentTurn(reqID)
				return
			}
		}

		// Phase 9: as soon as the first assistant token arrives for the initial
		// turn, fire a rapid sequence: simulate_user_input (like user pressing
		// Enter in Zed) + chat_message (like Helix's queue delivery). This
		// creates a 3-turn rapid cancel chain that previously caused a Task to
		// be dropped, breaking the oneshot channel and hanging the thread.
		if d.phase == 9 && !d.round.phase9RapidSent {
			threadID, _ := syncMsg.Data["acp_thread_id"].(string)
			if isAgentOutput(syncMsg.Data) && threadID == d.round.phase9ThreadID {
				d.round.phase9RapidSent = true
				agentName := d.round.agentName
				d.mu.Unlock()
				log.Printf("[%s] Phase 9: First assistant token arrived, sending rapid 2-message sequence", agentName)
				// Turn 2: simulate user typing in Zed (interrupt)
				d.sendSimulateUserInput(threadID, "User interrupt from Zed", d.round.reqID("phase9-user-input"), agentName)
				// Turn 3: simulate Helix queue delivery (arrives while turn 2 is starting)
				d.sendChatMessage("Queue delivery from Helix", d.round.reqID("phase9-queue"), agentName, threadID)
				return
			}
		}

	case "message_completed":
		acpThreadID, _ := syncMsg.Data["acp_thread_id"].(string)
		requestID, _ := syncMsg.Data["request_id"].(string)
		agentName := d.round.agentName
		currentPhaseForLog := d.phase
		numThreads := len(d.round.threadIDs)
		p11Done := d.round.phase11Completed

		// Log every message_completed for diagnostics
		log.Printf("[%s] ← message_completed: req=%s thread=%s phase=%d threads=%d p11done=%v",
			agentName, requestID, truncate(acpThreadID, 12), currentPhaseForLog, numThreads, p11Done)

		// Ignore completions from previous rounds. Two checks:
		// 1. Request ID must contain the current agent name
		// 2. Thread ID must belong to the current round
		//
		// Check 1 is a heuristic that only holds for the synthetic ids this
		// harness mints itself (req-phaseN-<agent>). The production-queue phases
		// (16/17) drive real Helix interactions, whose ids are ULIDs like
		// int_01kyry6ejk... and contain no agent name — so the heuristic rejects
		// LIVE completions for the current round and logs them as "wrong agent".
		// That is worse than useless during triage: it asserts the opposite of
		// what happened, and cost real time chasing a phantom routing bug when
		// Phase 17 was actually hitting a cancel race.
		//
		// Helix-minted ids are round-safe anyway (each round gets fresh sessions
		// and threads), so defer to the precise thread check below for them.
		isHelixInteractionID := strings.HasPrefix(requestID, "int_")
		if !isHelixInteractionID && !strings.Contains(requestID, agentName) {
			d.mu.Unlock()
			log.Printf("[%s] FILTERED completion (wrong agent): req=%s thread=%s",
				agentName, requestID, truncate(acpThreadID, 12))
			return
		}
		if !d.round.ownsThread(acpThreadID) && acpThreadID != "" {
			d.mu.Unlock()
			log.Printf("[%s] FILTERED completion (wrong thread): req=%s thread=%s known=%v",
				agentName, requestID, truncate(acpThreadID, 12), d.round.threadIDs)
			return
		}

		d.round.completions[acpThreadID] = append(d.round.completions[acpThreadID], requestID)
		currentPhase := d.phase

		// Validate request_id matches the current phase. Without this, stale
		// completions from phase N (arriving while d.phase is already N+1) would
		// be misattributed to phase N+1, causing false "phase completed" signals.
		// For example, a duplicate Phase 11 completion arriving while d.phase=12
		// would falsely set phase12Completed=true before Phase 12 sends its message.
		// All request IDs follow the pattern "req-phase{N}-...-{agent}" so prefix
		// matching works for all phases including 8 and 9 which have sub-IDs.
		expectedReqPrefix := fmt.Sprintf("req-phase%d-", currentPhase)
		if !strings.HasPrefix(requestID, expectedReqPrefix) {
			d.mu.Unlock()
			log.Printf("[%s] FILTERED completion (wrong phase): req=%s expected prefix=%s phase=%d",
				agentName, requestID, expectedReqPrefix, currentPhase)
			return
		}

		// Phase 8 needs two completions before the test can end: one for the cancelled
		// initial turn and one for the interrupt response.
		if currentPhase == 8 && acpThreadID == d.round.phase8ThreadID {
			d.round.phase8Completions++
			completions := d.round.phase8Completions
			d.mu.Unlock()
			log.Printf("[%s] Phase 8: Completion %d/2 for thread=%s req=%s",
				agentName, completions, truncate(acpThreadID, 12), requestID)
			if completions >= 2 {
				log.Printf("[%s] Phase 8: Both turns completed (cancelled + interrupt)", agentName)
				go d.advanceAfterCompletion(8)
			}
			return
		}

		// Phase 9: rapid 3-turn cancel. An earlier turn may be cancelled or
		// absorbed, but the thread must not hang: the last turn sent (the queue
		// delivery) has to complete, and the phase advances only then.
		if currentPhase == 9 && acpThreadID == d.round.phase9ThreadID {
			d.round.phase9Completions++
			completions := d.round.phase9Completions
			advance := requestID == d.round.reqID("phase9-queue") && d.claimAdvanceLocked(9)
			if advance {
				d.phase = 10
			}
			d.mu.Unlock()
			log.Printf("[%s] Phase 9: Completion %d for thread=%s req=%s",
				agentName, completions, truncate(acpThreadID, 12), requestID)
			if advance {
				log.Printf("[%s] Phase 9: Last queued turn completed -- thread did not hang", agentName)
				go d.runPhase10()
			}
			return
		}

		// Phase 15: capture completion timestamp + final assistant content
		// length so the validator can compare them against the streaming
		// samples recorded in phase15Adds.
		if currentPhase == 15 && acpThreadID == d.round.phase15ThreadID {
			d.round.phase15CompletedAt = time.Now()
			if n := len(d.round.phase15Adds); n > 0 {
				// The Stopped handler in Zed re-sends every entry with its final
				// content, so the last assistant sample carries the full response
				// length. (We use this as the denominator for the % check below.)
				d.round.phase15FinalLen = d.round.phase15Adds[n-1].contentLen
			}
		}

		d.mu.Unlock()

		log.Printf("[%s] Completed: thread=%s req=%s (phase %d)",
			agentName, truncate(acpThreadID, 12), requestID, currentPhase)

		go d.advanceAfterCompletion(currentPhase)
		return

	case "ui_state_response":
		d.round.uiStateResponses = append(d.round.uiStateResponses, *syncMsg)
		currentPhase := d.phase
		agentName := d.round.agentName
		queryID, _ := syncMsg.Data["query_id"].(string)
		activeView, _ := syncMsg.Data["active_view"].(string)
		threadID, _ := syncMsg.Data["thread_id"].(string)
		advance := currentPhase == 6 && d.claimAdvanceLocked(6)
		d.mu.Unlock()

		log.Printf("[%s] UI state: query_id=%s active_view=%s thread_id=%s (phase %d)",
			agentName, queryID, activeView, truncate(threadID, 12), currentPhase)

		if advance {
			go d.advanceAfterUiState()
		}
		return

	case "turn_cancelled":
		requestID, _ := syncMsg.Data["request_id"].(string)
		status, _ := syncMsg.Data["status"].(string)
		currentPhase := d.phase
		agentName := d.round.agentName

		if currentPhase == 13 && requestID == d.round.reqID("phase13") {
			d.round.phase13TurnCancelled = true
			d.round.phase13CancelStatus = status
			advance := d.claimAdvanceLocked(13)
			d.mu.Unlock()
			log.Printf("[%s] Phase 13: turn_cancelled received: request_id=%s status=%s", agentName, requestID, status)
			if advance {
				go d.advanceAfterPhase13()
			}
			return
		}
		if currentPhase == 14 && requestID == noopCancelRequestID {
			d.round.phase14TurnCancelled = true
			d.round.phase14CancelStatus = status
			advance := d.claimAdvanceLocked(14)
			d.mu.Unlock()
			log.Printf("[%s] Phase 14: turn_cancelled received: request_id=%s status=%s", agentName, requestID, status)
			if advance {
				go d.advanceAfterPhase14()
			}
			return
		}
		d.mu.Unlock()
		log.Printf("[%s] turn_cancelled (unexpected phase %d): request_id=%s status=%s", agentName, currentPhase, requestID, status)
		return

	case "thread_title_changed":
		title, _ := syncMsg.Data["title"].(string)
		acpThreadID, _ := syncMsg.Data["acp_thread_id"].(string)
		log.Printf("[%s] Title changed: thread=%s title=%q", d.round.agentName, truncate(acpThreadID, 12), title)

	case "thread_load_error":
		errMsg, _ := syncMsg.Data["error"].(string)
		acpThreadID, _ := syncMsg.Data["acp_thread_id"].(string)
		log.Printf("[%s] THREAD LOAD ERROR: %s (thread=%s)", d.round.agentName, errMsg, truncate(acpThreadID, 12))
	}

	d.mu.Unlock()
}

// --- Command helpers ---

func (d *testDriver) sendChatMessage(message, requestID, agentName string, acpThreadID ...string) {
	// For follow-up messages to an existing thread, use the production
	// SendChatMessage path which creates an interaction and sends the
	// command via the same code path as sendMessageToSpecTaskAgent.
	if len(acpThreadID) > 0 && acpThreadID[0] != "" {
		threadID := acpThreadID[0]
		mappings := d.srv.ContextMappings()
		if sessionID, ok := mappings[threadID]; ok {
			if err := d.srv.SendChatMessage(sessionID, message, requestID); err != nil {
				log.Printf("[test-server] WARNING: SendChatMessage failed for session %s: %v (falling back to QueueCommand)", sessionID, err)
			} else {
				return
			}
		}
	}

	// New thread (no acpThreadID or not in contextMappings yet) — send directly.
	data := map[string]interface{}{
		"message":    message,
		"request_id": requestID,
		"agent_name": agentName,
	}
	if len(acpThreadID) > 0 && acpThreadID[0] != "" {
		data["acp_thread_id"] = acpThreadID[0]
	}
	cmd := types.ExternalAgentCommand{Type: "chat_message", Data: data}
	if !d.srv.QueueCommand(d.agentID, cmd) {
		log.Printf("[test-server] WARNING: Failed to send command to agent %s", d.agentID)
	}
}

func isCompletedSlowMCPToolCall(data map[string]interface{}, requestID string) bool {
	if data["request_id"] != requestID || data["entry_type"] != "tool_call" || data["tool_status"] != "Completed" {
		return false
	}
	toolName, _ := data["tool_name"].(string)
	toolCallName, _ := data["tool_call_name"].(string)
	return strings.Contains(toolName, "slow_mcp_test_tool") || strings.Contains(toolCallName, "slow_mcp_test_tool")
}

func (d *testDriver) sendSimulateUserInput(acpThreadID, message, requestID, agentName string) {
	cmd := types.ExternalAgentCommand{
		Type: "simulate_user_input",
		Data: map[string]interface{}{
			"acp_thread_id": acpThreadID,
			"message":       message,
			"request_id":    requestID,
			"agent_name":    agentName,
		},
	}
	if !d.srv.QueueCommand(d.agentID, cmd) {
		d.abort("failed to send simulate_user_input to agent %s", d.agentID)
	}
}

func (d *testDriver) sendOpenThread(acpThreadID, agentName string) {
	data := map[string]interface{}{
		"acp_thread_id": acpThreadID,
	}
	if agentName != "" {
		data["agent_name"] = agentName
	}
	cmd := types.ExternalAgentCommand{
		Type: "open_thread",
		Data: data,
	}
	if !d.srv.QueueCommand(d.agentID, cmd) {
		log.Printf("[test-server] WARNING: Failed to send open_thread to agent %s", d.agentID)
	}
}

func (d *testDriver) sendCancelCurrentTurn(requestID string) {
	cmd := types.ExternalAgentCommand{
		Type: "cancel_current_turn",
		Data: map[string]interface{}{
			"request_id": requestID,
		},
	}
	if !d.srv.QueueCommand(d.agentID, cmd) {
		log.Printf("[test-server] WARNING: Failed to send cancel_current_turn to agent %s", d.agentID)
	}
}

func (d *testDriver) sendQueryUiState(queryID string) {
	cmd := types.ExternalAgentCommand{
		Type: "query_ui_state",
		Data: map[string]interface{}{
			"query_id": queryID,
		},
	}
	if !d.srv.QueueCommand(d.agentID, cmd) {
		log.Printf("[test-server] WARNING: Failed to send query_ui_state to agent %s", d.agentID)
	}
}

const phaseTimeout = 90 * time.Second

// lifecycleLongTurnCue asks the scripted lifecycle agent (plan-test-agent with
// E2E_SCRIPTED_LIFECYCLE=1) for a long, slowly streamed turn; every other prompt
// gets a short one. It goes on exactly the prompts whose turn must still be
// streaming when the driver acts on it. Model-backed agents read it as part of
// a request that already asks for a long answer. Must match longTurnCue in
// plan-test-agent.
const lifecycleLongTurnCue = "[e2e:long-turn]"

func longTurn(prompt string) string {
	return prompt + " " + lifecycleLongTurnCue
}

// Smoke mode: a single tool-call phase instead of the full suite. See the
// package comment. smokePhase is deliberately outside the 1..17 range so no
// phase-numbered branch elsewhere can mistake it for a real phase.
const (
	smokePhase      = 100
	smokeMagicValue = "4242"
	planFirstPhase  = 101
	planSecondPhase = 102
)

var smokeMode = os.Getenv("E2E_SMOKE") == "1"
var planMode = os.Getenv("E2E_PLAN") == "1"

// Absolute path, written by run_e2e.sh. Zed's file tools resolve a bare
// relative path against the worktree name ("project/magic-number.txt"), so an
// absolute path is the one form every agent resolves the same way.
var smokeMagicFile = envOr("E2E_SMOKE_FILE", "/test/project/magic-number.txt")

func envOr(name, fallback string) string {
	if v := os.Getenv(name); v != "" {
		return v
	}
	return fallback
}

// The completion router filters on a "req-phase{N}-" prefix, so the smoke
// request id has to follow the same convention or its completion is dropped.
var smokeReqTag = fmt.Sprintf("phase%d", smokePhase)

// startRound begins a round with either the smoke phase or the full phase chain.
func (d *testDriver) startRound() {
	if smokeMode {
		d.runSmokePhase()
		return
	}
	if planMode {
		d.runPlanFirstPhase()
		return
	}
	d.runPhase1()
}

// startPhaseTimeout arms a watchdog that aborts the run if the phase has
// neither advanced nor succeeded within phaseTimeout. It is for phases that
// wait on an event with no deadline of their own.
func (d *testDriver) startPhaseTimeout(phase int) {
	d.mu.Lock()
	gen := d.roundGeneration
	d.mu.Unlock()

	time.AfterFunc(phaseTimeout, func() {
		d.mu.Lock()
		stale := d.roundGeneration != gen || d.phase != phase || d.round.advancedPhases[phase]
		d.mu.Unlock()
		if !stale {
			d.abort("PHASE %d TIMED OUT after %s", phase, phaseTimeout)
		}
	})
}

// abort ends the run on a failure the sequential phase chain cannot recover
// from, after dumping the round state that diagnoses it. Callers must not hold
// d.mu.
func (d *testDriver) abort(format string, args ...interface{}) {
	d.mu.Lock()
	agent := d.round.agentName
	phase := d.phase
	threads := append([]string(nil), d.round.threadIDs...)
	completions := make(map[string][]string, len(d.round.completions))
	for k, v := range d.round.completions {
		completions[k] = v
	}
	events := d.round.events
	d.mu.Unlock()

	log.Printf("\n!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!")
	log.Printf("  [%s] ABORT in phase %d: %s", agent, phase, fmt.Sprintf(format, args...))
	log.Printf("!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!")
	log.Printf("[%s]   Events received: %d", agent, len(events))
	log.Printf("[%s]   Threads: %d %v", agent, len(threads), threads)
	log.Printf("[%s]   Completions: %v", agent, completions)
	for i := max(0, len(events)-10); i < len(events); i++ {
		data, _ := json.Marshal(events[i].Data)
		dataStr := string(data)
		if len(dataStr) > 200 {
			dataStr = dataStr[:200] + "..."
		}
		log.Printf("[%s]   event %d: type=%s data=%s", agent, i, events[i].EventType, dataStr)
	}
	os.Exit(1)
}

// --- Phase execution ---

// claimAdvanceLocked records that phase succeeded and reports whether this
// caller is the first to advance from it. Every advance path calls it before
// moving on: an event can be delivered twice (Zed re-sends entries on replay
// and reconnect), and advancing twice would run the next phase twice. The mark
// also stops the phase watchdog, which aborts solely on `d.phase != phase`,
// from failing a phase whose advance is still being scheduled. Callers hold
// d.mu.
func (d *testDriver) claimAdvanceLocked(phase int) bool {
	if d.round.advancedPhases[phase] {
		log.Printf("[%s] Phase %d: DUPLICATE success event ignored (already advanced)", d.round.agentName, phase)
		return false
	}
	d.round.advancedPhases[phase] = true
	return true
}

func (d *testDriver) advanceAfterCompletion(completedPhase int) {
	d.mu.Lock()
	agentName := d.round.agentName
	actualPhase := d.phase
	first := d.claimAdvanceLocked(completedPhase)
	d.mu.Unlock()
	if !first {
		return
	}
	log.Printf("[%s] advanceAfterCompletion(%d) called (current phase=%d)", agentName, completedPhase, actualPhase)

	switch completedPhase {
	case smokePhase:
		d.advanceToNextRound()
	case planFirstPhase:
		d.mu.Lock()
		d.phase = planSecondPhase
		d.mu.Unlock()
		d.runPlanSecondPhase()
	case planSecondPhase:
		d.advanceToNextRound()
	case 1:
		d.mu.Lock()
		d.phase = 2
		d.mu.Unlock()
		d.runPhase2()
	case 2:
		d.mu.Lock()
		d.phase = 3
		d.mu.Unlock()
		d.runPhase3()
	case 3:
		d.mu.Lock()
		d.phase = 4
		d.mu.Unlock()
		d.runPhase4()
	case 4:
		d.mu.Lock()
		d.phase = 5
		d.mu.Unlock()
		d.runPhase5()
	case 5:
		d.mu.Lock()
		d.phase = 6
		d.mu.Unlock()
		d.runPhase6()
	case 7:
		d.mu.Lock()
		d.phase = 8
		d.mu.Unlock()
		d.runPhase8()
	case 8:
		d.mu.Lock()
		d.phase = 9
		d.mu.Unlock()
		d.runPhase9()
	case 11:
		d.mu.Lock()
		d.round.phase11Completed = true
		d.phase = 12
		d.mu.Unlock()
		log.Printf("[%s] Phase 11: ✅ Routed message completed", agentName)
		d.runPhase12()
	case 12:
		d.mu.Lock()
		d.round.phase12Completed = true
		d.phase = 13
		d.mu.Unlock()
		log.Printf("[%s] Phase 12: ✅ Reconnect message completed", agentName)
		d.runPhase13()
	case 15:
		// Phase 15 done — advance to the production queue-path phases.
		d.mu.Lock()
		d.phase = 16
		d.mu.Unlock()
		d.runPhase16()
	case 16:
		// The phase-16 initial message (which established the queue thread) has
		// completed. Now run the queue defer + interrupt sub-tests, which drive
		// the production queue path and poll the store for outcomes.
		go d.runQueuePhases()
	}
}

func (d *testDriver) advanceAfterUiState() {
	d.mu.Lock()
	d.phase = 7
	d.mu.Unlock()
	d.runPhase7()
}

// advanceToNextRound validates the current round, then starts the next one or finishes.
func (d *testDriver) advanceToNextRound() {
	d.mu.Lock()
	agentName := d.round.agentName
	roundIdx := d.currentRoundIdx
	phase := d.phase
	eventCount := len(d.round.events)
	d.mu.Unlock()

	log.Printf("[%s] advanceToNextRound() called: round=%d phase=%d events=%d",
		agentName, roundIdx+1, phase, eventCount)

	// Validate current round
	result := d.validateRound()
	d.mu.Lock()
	d.roundResults = append(d.roundResults, result)
	d.currentRoundIdx++

	if d.currentRoundIdx >= len(d.agentRounds) {
		// All rounds complete
		d.mu.Unlock()
		log.Printf("[%s] All rounds complete, closing done channel", agentName)
		close(d.done)
		return
	}

	// Start next round. The generation bumps now so the finished round's
	// watchdogs go stale; the new round state is installed only after the
	// drain below, so trailing events land in the round they belong to.
	nextAgent := d.agentRounds[d.currentRoundIdx]
	d.roundGeneration++
	d.mu.Unlock()

	log.Printf("\n##################################################")
	log.Printf("  ROUND %d/%d: Agent = %s (after %s)", d.currentRoundIdx+1, len(d.agentRounds), nextAgent, agentName)
	log.Printf("##################################################")
	d.stampRoundAgentOnSeedSession(nextAgent)

	// Wait for stale events from the previous round to drain before starting.
	// Phase 11 sends a message via SendChatMessage whose completion may arrive
	// after the round advances. We need enough time for all trailing events to
	// be processed and filtered. This also gives time for the new agent to be
	// installed (e.g., Claude Code auto-installs via npm on first use).
	log.Printf("[test-server] Waiting 10s for previous round events to drain...")
	time.Sleep(10 * time.Second)

	d.mu.Lock()
	d.round = newRoundState(nextAgent)
	d.phase = 1
	d.mu.Unlock()
	d.startRound()
}

// runSmokePhase asks the agent to read a file and echo the number inside it.
// The value is not derivable from the prompt, so a correct answer proves the
// agent actually ran a tool rather than guessing.
func (d *testDriver) runSmokePhase() {
	d.mu.Lock()
	d.phase = smokePhase
	agent := d.round.agentName
	d.mu.Unlock()

	log.Printf("\n==================================================")
	log.Printf("  [%s] SMOKE: tool call + single value", agent)
	log.Printf("==================================================")
	d.startPhaseTimeout(smokePhase)
	d.sendChatMessage(
		"Use your file-reading tool to read the file "+smokeMagicFile+" at the root of this project. "+
			"Do not search for it. Reply with only the number it contains.",
		d.round.reqID(smokeReqTag), agent)
}

func (d *testDriver) runPlanFirstPhase() {
	d.mu.Lock()
	d.phase = planFirstPhase
	agent := d.round.agentName
	d.mu.Unlock()

	log.Printf("\n==================================================")
	log.Printf("  [%s] PLAN TURN 1: publish plan snapshots", agent)
	log.Printf("==================================================")
	d.startPhaseTimeout(planFirstPhase)
	d.sendChatMessage("Publish the deterministic first-turn plan.", d.round.reqID("phase101"), agent)
}

func (d *testDriver) runPlanSecondPhase() {
	d.mu.Lock()
	agent := d.round.agentName
	if len(d.round.threadIDs) == 0 {
		d.mu.Unlock()
		d.abort("no thread from plan turn 1")
	}
	threadID := d.round.threadIDs[0]
	d.mu.Unlock()

	log.Printf("\n==================================================")
	log.Printf("  [%s] PLAN TURN 2: no plan (must clear turn 1)", agent)
	log.Printf("==================================================")
	d.startPhaseTimeout(planSecondPhase)
	d.sendChatMessage("Reply without publishing a plan.", d.round.reqID("phase102"), agent, threadID)
}

// validateSmokeRound checks the single smoke phase. Callers must hold d.mu.
func (d *testDriver) validateSmokeRound() roundResult {
	agent := d.round.agentName
	var errors []string

	if len(d.filterRoundEvents("thread_created")) < 1 {
		errors = append(errors, "Smoke: no thread_created event")
	}
	if !d.hasRoundCompletion(d.round.reqID(smokeReqTag)) {
		errors = append(errors, "Smoke: no message_completed for "+d.round.reqID(smokeReqTag))
	}

	// The magic value must appear in a completed response. Smoke mode runs one
	// turn, and the interaction for a brand-new thread carries no PromptMessage
	// (it is created by thread_created, before any prompt text is attached), so
	// match on the response alone rather than trying to identify the prompt.
	found := false
	for _, i := range d.store.GetAllInteractions() {
		if strings.Contains(i.ResponseMessage, smokeMagicValue) {
			found = true
			log.Printf("[%s] Smoke: ✅ agent returned %s via tool call (interaction %s, state=%s)",
				agent, smokeMagicValue, truncate(i.ID, 12), i.State)
			break
		}
		log.Printf("[%s] Smoke: interaction %s state=%s response=%q",
			agent, truncate(i.ID, 12), i.State, truncate(i.ResponseMessage, 200))
	}
	if !found {
		errors = append(errors, "Smoke: response never contained magic value "+smokeMagicValue)
	}

	return roundResult{agentName: agent, passed: len(errors) == 0, errors: errors}
}

func planEntries(interaction *types.Interaction) ([]map[string]interface{}, error) {
	var entries []struct {
		Type    string `json:"type"`
		Content string `json:"content"`
	}
	if err := json.Unmarshal(interaction.ResponseEntries, &entries); err != nil {
		return nil, err
	}
	for _, entry := range entries {
		if entry.Type != "plan" {
			continue
		}
		var payload struct {
			Steps []map[string]interface{} `json:"steps"`
		}
		if err := json.Unmarshal([]byte(entry.Content), &payload); err != nil {
			return nil, err
		}
		return payload.Steps, nil
	}
	return nil, fmt.Errorf("no plan entry")
}

func (d *testDriver) validatePlanRound() roundResult {
	agent := d.round.agentName
	var errors []string

	if len(d.filterRoundEvents("thread_created")) != 1 {
		errors = append(errors, fmt.Sprintf("Plan: expected one thread, got %d", len(d.filterRoundEvents("thread_created"))))
	}
	if !d.hasRoundCompletion(d.round.reqID("phase101")) {
		errors = append(errors, "Plan: first turn did not complete")
	}
	if !d.hasRoundCompletion(d.round.reqID("phase102")) {
		errors = append(errors, "Plan: second turn did not complete")
	}

	foundEmptyResetEvent := false
	for _, event := range d.round.events {
		if event.EventType != "message_added" || event.Data["request_id"] != d.round.reqID("phase102") || event.Data["entry_type"] != "plan" {
			continue
		}
		content, _ := event.Data["content"].(string)
		if strings.Contains(content, `"steps":[]`) {
			foundEmptyResetEvent = true
		}
	}
	if !foundEmptyResetEvent {
		errors = append(errors, "Plan: second turn did not emit an empty plan snapshot")
	}

	// The agent reports the MCP servers session/new handed it. Zed resolves
	// those from the project's worktrees, and headless creates the project
	// before its worktrees exist — so a regression here hands the agent an
	// empty list and every MCP tool silently disappears for the whole thread.
	// See zed-industries/zed#64611 and helixml/zed#101.
	{
		report := ""
		for _, event := range d.round.events {
			if event.EventType != "message_added" {
				continue
			}
			if content, _ := event.Data["content"].(string); strings.Contains(content, "MCP_SERVERS:") {
				report = content
			}
		}
		switch {
		case report == "":
			errors = append(errors, "Plan: agent never reported its MCP servers (expected an MCP_SERVERS: line)")
		case !strings.Contains(report, "slow-mcp-test"):
			errors = append(errors, fmt.Sprintf(
				"Plan: agent was handed no slow-mcp-test MCP server (%q) — check mcp_servers_for_project / resolve_all_context_server_settings",
				strings.TrimSpace(report)))
		default:
			log.Printf("[%s] Plan: agent received MCP servers: %s", agent, strings.TrimSpace(report))
		}
	}

	var first, second *types.Interaction
	for _, interaction := range d.store.GetAllInteractions() {
		switch {
		case strings.Contains(interaction.ResponseMessage, "First turn complete."):
			first = interaction
		case strings.Contains(interaction.ResponseMessage, "Second turn has no plan."):
			second = interaction
		}
	}
	if first == nil {
		errors = append(errors, "Plan: first interaction was not persisted")
	} else if steps, err := planEntries(first); err != nil {
		errors = append(errors, "Plan: first interaction has no valid plan: "+err.Error())
	} else if len(steps) != 2 {
		errors = append(errors, fmt.Sprintf("Plan: first interaction has %d steps, expected 2", len(steps)))
	} else if steps[0]["step"] != "Inspect the plan pipeline" || steps[0]["status"] != "completed" ||
		steps[1]["step"] != "Verify turn isolation" || steps[1]["status"] != "inProgress" {
		errors = append(errors, fmt.Sprintf("Plan: first interaction did not persist the latest snapshot: %#v", steps))
	}
	if second == nil {
		errors = append(errors, "Plan: second interaction was not persisted")
	} else if steps, err := planEntries(second); err != nil {
		errors = append(errors, "Plan: second interaction has no reset snapshot: "+err.Error())
	} else if len(steps) != 0 {
		errors = append(errors, fmt.Sprintf("Plan: second interaction retained %d stale steps", len(steps)))
	}

	return roundResult{agentName: agent, passed: len(errors) == 0, errors: errors}
}

func (d *testDriver) runPhase1() {
	agent := d.round.agentName
	log.Printf("\n==================================================")
	log.Printf("  [%s] PHASE 1: Basic thread creation", agent)
	log.Printf("==================================================")
	d.startPhaseTimeout(1)
	prompt := "Call slow_mcp_test_tool, then reply with just the number 4."
	if agent == "lifecycle-test-agent" {
		prompt = "What is 2 + 2? Reply with just the number."
	}
	d.sendChatMessage(prompt, d.round.reqID("phase1"), agent)
}

func (d *testDriver) runPhase2() {
	agent := d.round.agentName
	log.Printf("\n==================================================")
	log.Printf("  [%s] PHASE 2: Follow-up on existing thread", agent)
	log.Printf("==================================================")
	d.startPhaseTimeout(2)
	d.mu.Lock()
	if len(d.round.threadIDs) == 0 {
		d.mu.Unlock()
		d.abort("no thread IDs captured from phase 1")
	}
	tid := d.round.threadIDs[0]
	d.mu.Unlock()

	log.Printf("[%s] Using thread from phase 1: %s", agent, truncate(tid, 16))
	d.sendChatMessage("What is 3 + 3? Reply with just the number.", d.round.reqID("phase2"), agent, tid)
}

func (d *testDriver) runPhase3() {
	agent := d.round.agentName
	log.Printf("\n==================================================")
	log.Printf("  [%s] PHASE 3: New thread (simulating thread transition)", agent)
	log.Printf("==================================================")
	d.startPhaseTimeout(3)
	d.sendChatMessage("What is 10 + 10? Reply with just the number.", d.round.reqID("phase3"), agent)
}

func (d *testDriver) runPhase4() {
	agent := d.round.agentName
	log.Printf("\n==================================================")
	log.Printf("  [%s] PHASE 4: Follow-up to non-visible thread", agent)
	log.Printf("==================================================")
	d.startPhaseTimeout(4)
	d.mu.Lock()
	if len(d.round.threadIDs) < 2 {
		d.mu.Unlock()
		d.abort("need at least 2 threads")
	}
	tid := d.round.threadIDs[0]
	d.mu.Unlock()

	log.Printf("[%s] Sending back to Thread A (non-visible): %s", agent, truncate(tid, 16))
	d.sendChatMessage("What is 5 + 5? Reply with just the number.", d.round.reqID("phase4"), agent, tid)
}

func (d *testDriver) runPhase5() {
	agent := d.round.agentName
	log.Printf("\n==================================================")
	log.Printf("  [%s] PHASE 5: Simulate user input (Zed -> Helix sync)", agent)
	log.Printf("==================================================")
	d.startPhaseTimeout(5)
	d.mu.Lock()
	if len(d.round.threadIDs) == 0 {
		d.mu.Unlock()
		d.abort("no thread IDs captured from phase 1")
	}
	tid := d.round.threadIDs[0]
	d.mu.Unlock()

	log.Printf("[%s] Sending simulate_user_input to thread: %s", agent, truncate(tid, 16))
	d.sendSimulateUserInput(tid, "This message was typed by the user in Zed", d.round.reqID("phase5"), agent)
}

func (d *testDriver) runPhase6() {
	agent := d.round.agentName
	log.Printf("\n==================================================")
	log.Printf("  [%s] PHASE 6: Query UI state", agent)
	log.Printf("==================================================")
	d.startPhaseTimeout(6)
	d.sendQueryUiState(fmt.Sprintf("query-phase6-%s", agent))
}

func (d *testDriver) runPhase7() {
	agent := d.round.agentName
	log.Printf("\n==================================================")
	log.Printf("  [%s] PHASE 7: Open thread + follow-up chat", agent)
	log.Printf("==================================================")
	d.startPhaseTimeout(7)
	d.mu.Lock()
	if len(d.round.threadIDs) < 2 {
		d.mu.Unlock()
		d.abort("need at least 2 threads")
	}
	// Open Thread B (created in phase 3), then send a follow-up
	tid := d.round.threadIDs[1]
	d.round.phase7ExpectedThreadID = tid
	d.mu.Unlock()

	log.Printf("[%s] Opening Thread B: %s", agent, truncate(tid, 16))
	d.sendOpenThread(tid, agent)
}

func (d *testDriver) runPhase8() {
	agent := d.round.agentName
	log.Printf("\n==================================================")
	log.Printf("  [%s] PHASE 8: Mid-stream interrupt", agent)
	log.Printf("==================================================")
	d.startPhaseTimeout(8)
	// Send a question that will generate a streaming response long enough for us
	// to send an interrupt before it completes. The syncEventCallback will fire the
	// interrupt the moment the first assistant token arrives.
	d.sendChatMessage(
		longTurn("Write me a detailed explanation of recursion with three worked examples."),
		d.round.reqID("phase8-initial"),
		agent,
	)
}

func (d *testDriver) runPhase9() {
	agent := d.round.agentName
	log.Printf("\n==================================================")
	log.Printf("  [%s] PHASE 9: Rapid 3-turn cancel (regression test)", agent)
	log.Printf("==================================================")
	d.startPhaseTimeout(9)
	log.Println("  Sends chat_message, then while streaming, fires")
	log.Println("  simulate_user_input + chat_message back-to-back.")
	log.Println("  Without the fix, the thread hangs permanently.")

	// Reuse the phase 8 thread (it completed, so we can send follow-ups).
	d.mu.Lock()
	d.round.phase9ThreadID = d.round.phase8ThreadID
	d.mu.Unlock()

	// Turn 1: start a bounded streaming response. The syncEventCallback will
	// fire the rapid sequence as soon as the first assistant token arrives.
	d.sendChatMessage(
		longTurn("Output the numbers 1 through 100, one per line, and nothing else."),
		d.round.reqID("phase9-initial"),
		agent,
		d.round.phase8ThreadID,
	)
}

func (d *testDriver) runPhase10() {
	agent := d.round.agentName
	log.Printf("\n==================================================")
	log.Printf("  [%s] PHASE 10: User-created thread (multi-thread sync)", agent)
	log.Printf("==================================================")
	d.startPhaseTimeout(10)
	log.Println("  Injects a synthetic user_created_thread event via")
	log.Println("  ProcessSyncEvent, then verifies session + work session")
	log.Println("  are created, then sends a chat on the new thread.")

	// Generate a new thread ID for the user-created thread
	newThreadID := fmt.Sprintf("user-thread-%s-%d", agent, time.Now().UnixNano())
	d.mu.Lock()
	d.round.phase10NewThreadID = newThreadID
	d.mu.Unlock()

	// Find the session ID from Phase 1 (the first thread's session).
	// ProcessSyncEvent needs a valid session ID that exists in the store.
	// The agentID is the WebSocket connection ID, not necessarily a session
	// in the store. The Phase 1 thread_created handler created a session
	// which we can find via contextMappings.
	d.mu.Lock()
	firstThreadID := ""
	if len(d.round.threadIDs) > 0 {
		firstThreadID = d.round.threadIDs[0]
	}
	d.mu.Unlock()

	existingSessionID := ""
	if firstThreadID != "" {
		mappings := d.srv.ContextMappings()
		existingSessionID = mappings[firstThreadID]
	}
	if existingSessionID == "" {
		d.abort("no existing session found to use as parent")
		return
	}

	log.Printf("[%s] Phase 10: Using existing session %s as parent for user-created thread", agent, existingSessionID)

	// Inject user_created_thread via ProcessSyncEvent (bypasses WebSocket —
	// tests the Helix handler directly since Zed can't send this in headless mode)
	syncMsg := &types.SyncMessage{
		EventType: "user_created_thread",
		Data: map[string]interface{}{
			"acp_thread_id": newThreadID,
			"title":         fmt.Sprintf("User Thread (%s)", agent),
		},
	}

	if err := d.srv.ProcessSyncEvent(existingSessionID, syncMsg); err != nil {
		d.abort("injecting user_created_thread: %v", err)
		return
	}

	log.Printf("[%s] Phase 10: Injected user_created_thread for thread=%s", agent, truncate(newThreadID, 12))

	// ProcessSyncEvent handles the event synchronously, so the mapping exists now.
	mappings := d.srv.ContextMappings()
	if sessionID, ok := mappings[newThreadID]; ok {
		log.Printf("[%s] Phase 10: ✅ New session created: %s", agent, sessionID)
	} else {
		log.Printf("[%s] Phase 10: ❌ No session mapping found for thread %s", agent, truncate(newThreadID, 12))
	}

	// Verify work session and zed thread records were created in the store
	d.mu.Lock()
	d.round.phase10WorkSessionFound = false
	d.mu.Unlock()

	// Check store for the new session's work session
	sessions := d.store.GetAllSessions()
	for _, ses := range sessions {
		if ses.Metadata.ZedThreadID == newThreadID {
			log.Printf("[%s] Phase 10: ✅ Found session in store: %s (ZedThreadID=%s, SpecTaskID=%s)",
				agent, ses.ID, truncate(ses.Metadata.ZedThreadID, 12), ses.Metadata.SpecTaskID)
			d.mu.Lock()
			d.round.phase10WorkSessionFound = true
			d.mu.Unlock()
			break
		}
	}

	if !d.round.phase10WorkSessionFound {
		log.Printf("[%s] Phase 10: ❌ No session found in store with ZedThreadID=%s", agent, truncate(newThreadID, 12))
	}

	// Chain to Phase 11
	go func() {
		d.mu.Lock()
		d.phase = 11
		d.mu.Unlock()
		d.runPhase11()
	}()
}

func (d *testDriver) runPhase11() {
	agent := d.round.agentName
	log.Printf("\n==================================================")
	log.Printf("  [%s] PHASE 11: Spectask routing (most recently active session)", agent)
	log.Printf("==================================================")
	d.startPhaseTimeout(11)
	log.Println("  Sets SpecTaskID on Thread A and B sessions, then uses")
	log.Println("  FindConnectedSessionForSpecTask to verify routing picks")
	log.Println("  the most recently active thread, sends a message, and")
	log.Println("  verifies the response arrives on the correct session.")

	ctx := context.Background()
	specTaskID := fmt.Sprintf("spectask-e2e-%s-%d", agent, time.Now().UnixNano())

	// We need at least 2 threads (Thread A from phase 1, Thread B from phase 3)
	d.mu.Lock()
	if len(d.round.threadIDs) < 2 {
		d.mu.Unlock()
		d.abort("need at least 2 threads, got %d", len(d.round.threadIDs))
		return
	}
	threadA := d.round.threadIDs[0]
	threadB := d.round.threadIDs[1]
	d.mu.Unlock()

	mappings := d.srv.ContextMappings()
	sessionA := mappings[threadA]
	sessionB := mappings[threadB]

	if sessionA == "" || sessionB == "" {
		d.abort("missing session mappings (A=%s, B=%s)", sessionA, sessionB)
		return
	}

	// Set SpecTaskID on both sessions
	for _, sid := range []string{sessionA, sessionB} {
		ses, err := d.store.GetSession(ctx, sid)
		if err != nil {
			d.abort("getting session %s: %v", sid, err)
			return
		}
		ses.Metadata.SpecTaskID = specTaskID
		if _, err := d.store.UpdateSession(ctx, *ses); err != nil {
			d.abort("updating session %s: %v", sid, err)
			return
		}
	}

	// Thread B should be more recently active (Phase 7 completed on it).
	// Verify routing picks Thread B's session.
	specTask := &types.SpecTask{ID: specTaskID}
	d.store.SeedSpecTask(specTask)
	routedSessionID, err := d.srv.FindConnectedSessionForSpecTask(ctx, specTask)
	if err != nil {
		d.abort("FindConnectedSessionForSpecTask failed: %v", err)
		return
	}

	d.mu.Lock()
	d.round.phase11RoutedSessionID = routedSessionID
	d.round.phase11ExpectedThreadID = threadB
	d.mu.Unlock()

	if routedSessionID == sessionB {
		log.Printf("[%s] Phase 11: ✅ Routing picked Thread B's session %s (most recently active)", agent, truncate(sessionB, 12))
	} else if routedSessionID == sessionA {
		log.Printf("[%s] Phase 11: ⚠️ Routing picked Thread A's session %s (expected Thread B)", agent, truncate(sessionA, 12))
	} else {
		log.Printf("[%s] Phase 11: ⚠️ Routing picked unexpected session %s", agent, truncate(routedSessionID, 12))
	}

	// Send a message via the routed session and wait for completion
	reqID := d.round.reqID("phase11")
	if err := d.srv.SendChatMessage(routedSessionID, "What is 7 + 7? Reply with just the number.", reqID); err != nil {
		d.abort("SendChatMessage failed: %v", err)
		return
	}

	log.Printf("[%s] Phase 11: Sent message to routed session %s, waiting for completion...", agent, truncate(routedSessionID, 12))
	// Completion will be detected by syncEventCallback when message_completed arrives
}

func (d *testDriver) runPhase12() {
	agent := d.round.agentName
	log.Printf("\n==================================================")
	log.Printf("  [%s] PHASE 12: Reconnect test (kill Zed, reconnect, verify delivery)", agent)
	log.Printf("==================================================")
	d.startPhaseTimeout(12)
	log.Println("  Creates signal file to request Zed restart, then waits")
	log.Println("  for reconnection. After Zed reconnects, sends a chat")
	log.Println("  message to Thread A and verifies message_completed.")

	// Create signal file to tell run_e2e.sh to restart Zed
	signalFile := "/tmp/zed-restart-requested"
	if err := os.WriteFile(signalFile, []byte("phase12"), 0644); err != nil {
		d.abort("creating signal file: %v", err)
		return
	}
	log.Printf("[%s] Phase 12: Created signal file %s, waiting for Zed to disconnect and reconnect...", agent, signalFile)
	// The agent_ready handler will detect the reconnection (phase == 12) and send
	// the chat message to Thread A. syncEventCallback will handle
	// message_completed and call advanceAfterCompletion(12).
}

func (d *testDriver) runPhase13() {
	agent := d.round.agentName
	log.Printf("\n==================================================")
	log.Printf("  [%s] PHASE 13: Helix-initiated cancel (cancel_current_turn)", agent)
	log.Printf("==================================================")
	d.startPhaseTimeout(13)
	log.Println("  Sends a chat_message to start a streaming turn, then")
	log.Println("  fires cancel_current_turn when the first assistant token")
	log.Println("  arrives. Verifies Zed responds with turn_cancelled (status=cancelled).")

	// Send a long-running question that will produce streaming output.
	// The syncEventCallback will fire cancel_current_turn when the first
	// assistant token arrives.
	d.sendChatMessage(
		longTurn("Write a detailed explanation of binary search trees with three worked examples."),
		d.round.reqID("phase13"),
		agent,
	)
}

func (d *testDriver) advanceAfterPhase13() {
	d.mu.Lock()
	agentName := d.round.agentName
	d.mu.Unlock()
	log.Printf("[%s] Phase 13: ✅ turn_cancelled received, advancing to phase 14", agentName)

	d.mu.Lock()
	d.phase = 14
	d.mu.Unlock()
	d.runPhase14()
}

func (d *testDriver) runPhase14() {
	agent := d.round.agentName
	log.Printf("\n==================================================")
	log.Printf("  [%s] PHASE 14: Cancel no-op (bogus request_id)", agent)
	log.Printf("==================================================")
	d.startPhaseTimeout(14)
	log.Println("  Sends cancel_current_turn with a request_id that doesn't")
	log.Println("  correspond to any active turn. Verifies Zed responds with")
	log.Println("  turn_cancelled (status=noop).")

	d.sendCancelCurrentTurn(noopCancelRequestID)
}

// noopCancelRequestID matches no turn, so Phase 14's cancel must be a no-op.
const noopCancelRequestID = "bogus-request-id-that-does-not-exist"

func (d *testDriver) advanceAfterPhase14() {
	d.mu.Lock()
	agentName := d.round.agentName
	d.phase = 15
	d.mu.Unlock()
	log.Printf("[%s] Phase 14: ✅ turn_cancelled (noop) received, advancing to phase 15", agentName)
	d.runPhase15()
}

func (d *testDriver) runPhase15() {
	agent := d.round.agentName
	log.Printf("\n==================================================")
	log.Printf("  [%s] PHASE 15: Streaming patches arrive incrementally", agent)
	log.Printf("==================================================")
	d.startPhaseTimeout(15)
	log.Println("  Sends a long prose prompt and records the timestamp +")
	log.Println("  content length of every assistant message_added event.")
	log.Println("  Asserts streaming patches arrive throughout the response,")
	log.Println("  not bunched at the end (i.e. the streaming-reveal task in")
	log.Println("  acp_thread.rs re-emits EntryUpdated after each drain so")
	log.Println("  external_websocket_sync sees fresh content as it grows).")

	// Long-form, plain-prose prompt with NO tool calls. ~400 words gives ~30+
	// streaming chunks at typical model token rates, well above the >=5 sample
	// threshold. The "no tools" instruction matters: tool calls would split the
	// response into many short text entries and obscure the streaming-cadence
	// signal we want to assert on.
	d.sendChatMessage(
		longTurn("Write a 400-word essay about the history of the printing press in plain prose. "+
			"No headings, no bullet lists, no tool calls — just a single flowing essay."),
		d.round.reqID("phase15"),
		agent,
	)
}

// runPhase16 establishes a thread for the production queue-path phases by
// sending an ordinary message. When it completes (case 16), runQueuePhases()
// drives the queue itself. Establishing the thread up front keeps the queue
// tests off the first-message boot-race path so they exercise the steady-state
// busy-defer / interrupt behaviour cleanly.
func (d *testDriver) runPhase16() {
	agent := d.round.agentName
	log.Printf("\n==================================================")
	log.Printf("  [%s] PHASE 16: Production queue path — establish thread", agent)
	log.Printf("==================================================")
	d.startPhaseTimeout(16)
	d.sendChatMessage("What is 6 + 6? Reply with just the number.", d.round.reqID("phase16"), agent)
}

// findInteractionByPromptID returns (interactionID, state) for the interaction
// the queue created from the given prompt-history entry, or ("","") if none yet.
func (d *testDriver) findInteractionByPromptID(promptID string) (string, string) {
	for _, in := range d.store.GetAllInteractions() {
		if in.PromptID == promptID {
			return in.ID, string(in.State)
		}
	}
	return "", ""
}

// storeRecheckInterval backstops waitForStore for store writes that happen off
// the sync-event path, such as the queue dispatching its next prompt from a
// goroutine after a completion.
const storeRecheckInterval = 250 * time.Millisecond

// waitForStore returns true once cond holds, or false after timeout. It
// re-checks after every processed sync event and every storeRecheckInterval.
func (d *testDriver) waitForStore(cond func() bool, timeout time.Duration) bool {
	deadline := time.NewTimer(timeout)
	defer deadline.Stop()
	recheck := time.NewTicker(storeRecheckInterval)
	defer recheck.Stop()
	for !cond() {
		select {
		case <-d.storeChanged:
		case <-recheck.C:
		case <-deadline.C:
			return cond()
		}
	}
	return true
}

// waitInteractionStreaming waits until the interaction for promptID has
// streamed assistant content — the same precondition Phase 8 uses before
// interrupting, so the second message lands mid-turn rather than before the turn
// has started (cancelling a not-yet-started turn leaves the follow-up wedged).
// Queue interactions use their interaction id as the request id.
func (d *testDriver) waitInteractionStreaming(promptID string, timeout time.Duration) bool {
	return d.waitForStore(func() bool {
		interactionID, _ := d.findInteractionByPromptID(promptID)
		d.mu.Lock()
		defer d.mu.Unlock()
		return interactionID != "" && d.round.streamingRequests[interactionID]
	}, timeout)
}

// waitInteractionState waits until the interaction for promptID reaches one of
// wantStates.
func (d *testDriver) waitInteractionState(promptID string, wantStates map[string]bool, timeout time.Duration) bool {
	return d.waitForStore(func() bool {
		_, st := d.findInteractionByPromptID(promptID)
		return wantStates[st]
	}, timeout)
}

// runQueuePhases drives the production send path against live Zed:
//
//	Phase 16 (defer): enqueue interrupt=false while the agent is busy and assert
//	  it is HELD (no concurrent interaction) then delivered as the next turn once
//	  idle — the concurrent-mid-turn incident, now fixed.
//	Phase 17 (interrupt): enqueue interrupt=true while busy and assert it cancels
//	  the running turn (interaction → interrupted) and its own message is delivered.
//
// Driven by store waits because queue prompts get generated request_ids that
// don't flow through the phase-completion switch. Every wait is bounded and
// either aborts or records a failure for validation, so these phases do not
// arm the phase watchdog: its 90s would undercut their own (longer) budgets
// on a slow model-backed round.
func (d *testDriver) runQueuePhases() {
	agent := d.round.agentName
	d.mu.Lock()
	threadID := d.round.queueThreadID
	d.mu.Unlock()

	// Resolve the child session that owns the established thread — that's what we
	// enqueue onto (its ZedThreadID drives sendQueuedPromptToSession).
	var sessID string
	for _, s := range d.store.GetAllSessions() {
		if s.Metadata.ZedThreadID == threadID {
			sessID = s.ID
			break
		}
	}
	if sessID == "" {
		d.abort("no session found for queue thread %s", truncate(threadID, 12))
	}
	waiting := map[string]bool{"waiting": true}
	complete := map[string]bool{"complete": true}
	interrupted := map[string]bool{"interrupted": true}

	// ---- Phase 16: busy-defer + deliver-when-idle (interrupt=false) ----
	log.Printf("\n==================================================")
	log.Printf("  [%s] PHASE 16: Queue busy-defer (interrupt=false)", agent)
	log.Printf("==================================================")

	promptA, err := d.srv.EnqueueQueuedPrompt(sessID, longTurn("Count slowly from 1 to 40, writing one number per line with a short fact about each."), false)
	if err != nil {
		d.abort("enqueue A failed: %v", err)
	}
	if !d.waitInteractionState(promptA, waiting, 15*time.Second) {
		d.abort("turn A never became waiting")
	}
	// Wait until A is actively streaming so the session is genuinely busy when we
	// enqueue B (avoids racing a fast turn that completes before B is queued).
	if !d.waitInteractionStreaming(promptA, 30*time.Second) {
		d.abort("turn A never started streaming")
	}
	// Agent is now busy on A. Enqueue B (interrupt=false): must be HELD.
	promptB, err := d.srv.EnqueueQueuedPrompt(sessID, "Reply with exactly this one sentence: Whales are mammals.", false)
	if err != nil {
		d.abort("enqueue B failed: %v", err)
	}
	if inID, _ := d.findInteractionByPromptID(promptB); inID != "" {
		log.Printf("[%s] Phase 16: FAIL — B was dispatched concurrently (interaction %s) instead of deferred", agent, truncate(inID, 12))
	} else {
		d.mu.Lock()
		d.round.phase16Deferred = true
		d.mu.Unlock()
		log.Printf("[%s] Phase 16: ✅ interrupt=false HELD while busy (no concurrent interaction)", agent)
	}
	// Once A completes, the production completion handler drains the queue and B
	// is delivered as the next turn.
	if d.waitInteractionState(promptB, complete, 75*time.Second) {
		d.mu.Lock()
		d.round.phase16Delivered = true
		d.mu.Unlock()
		log.Printf("[%s] Phase 16: ✅ deferred message delivered as next turn once idle", agent)
	} else {
		log.Printf("[%s] Phase 16: FAIL — deferred message never delivered", agent)
	}

	// ---- Phase 17: interrupt (interrupt=true cancels + delivers) ----
	d.mu.Lock()
	d.phase = 17
	d.mu.Unlock()
	log.Printf("\n==================================================")
	log.Printf("  [%s] PHASE 17: Queue interrupt (interrupt=true)", agent)
	log.Printf("==================================================")

	promptX, err := d.srv.EnqueueQueuedPrompt(sessID, longTurn("Count slowly from 1 to 60, one number per line, with a short sentence about each."), false)
	if err != nil {
		d.abort("enqueue X failed: %v", err)
	}
	if !d.waitInteractionState(promptX, waiting, 15*time.Second) {
		d.abort("turn X never became waiting")
	}
	// Interrupt only once X is actively streaming (cancelling a not-yet-started
	// turn leaves the follow-up wedged — same precondition Phase 8 relies on).
	if !d.waitInteractionStreaming(promptX, 30*time.Second) {
		d.abort("turn X never started streaming")
	}
	// Interrupt while X is streaming: cancel-then-send via processInterruptPrompt.
	promptY, err := d.srv.EnqueueQueuedPrompt(sessID, "Stop counting — just say 'done'.", true)
	if err != nil {
		d.abort("enqueue Y (interrupt) failed: %v", err)
	}
	if d.waitInteractionState(promptX, interrupted, 30*time.Second) {
		d.mu.Lock()
		d.round.phase17Interrupted = true
		d.mu.Unlock()
		log.Printf("[%s] Phase 17: ✅ interrupt cancelled the running turn (X → interrupted)", agent)
	} else {
		log.Printf("[%s] Phase 17: FAIL — running turn X was not interrupted", agent)
	}
	if d.waitInteractionState(promptY, complete, 60*time.Second) {
		d.mu.Lock()
		d.round.phase17Delivered = true
		d.mu.Unlock()
		log.Printf("[%s] Phase 17: ✅ interrupt message delivered", agent)
	} else {
		log.Printf("[%s] Phase 17: FAIL — interrupt message never delivered", agent)
	}

	d.runSteerPhase(sessID)

	d.advanceToNextRound()
}

// interactionByPromptID returns the stored interaction created for promptID.
func (d *testDriver) interactionByPromptID(promptID string) *types.Interaction {
	for _, in := range d.store.GetAllInteractions() {
		if in.PromptID == promptID {
			return in
		}
	}
	return nil
}

// runSteerPhase is Phase 18: a steer prompt enqueued while the agent is busy.
// When Zed reported the agent can steer, it is dispatched immediately and the
// running turn is NOT cancelled: the steered-from interaction completes at the
// split and the steer's own interaction gets the rest of the turn. Without
// steering support it is held until the turn ends, like a queued prompt.
func (d *testDriver) runSteerPhase(sessID string) {
	agent := d.round.agentName
	d.mu.Lock()
	d.phase = 18
	d.mu.Unlock()
	log.Printf("\n==================================================")
	log.Printf("  [%s] PHASE 18: Queue steer (steer=true)", agent)
	log.Printf("==================================================")

	var failures []string
	fail := func(format string, args ...interface{}) {
		msg := fmt.Sprintf(format, args...)
		log.Printf("[%s] Phase 18: FAIL — %s", agent, msg)
		failures = append(failures, msg)
	}
	waiting := map[string]bool{"waiting": true}
	complete := map[string]bool{"complete": true}

	session, err := d.store.GetSession(context.Background(), sessID)
	if err != nil {
		d.abort("load session %s: %v", sessID, err)
	}
	steeringSupported := session.Metadata.AgentSteeringSupported
	log.Printf("[%s] Phase 18: agent reported steering_supported=%v", agent, steeringSupported)
	// The native agent and the scripted ACP agent both steer; anything that
	// does must say so, or Helix silently degrades every steer to a queue.
	if (agent == "zed-agent" || agent == "lifecycle-test-agent") && !steeringSupported {
		fail("agent did not report steering support")
	}

	promptS, err := d.srv.EnqueueQueuedPrompt(sessID, longTurn("Count slowly from 1 to 60, one number per line, with a short sentence about each."), false)
	if err != nil {
		d.abort("enqueue S failed: %v", err)
	}
	if !d.waitInteractionState(promptS, waiting, 15*time.Second) {
		d.abort("turn S never became waiting")
	}
	if !d.waitInteractionStreaming(promptS, 30*time.Second) {
		d.abort("turn S never started streaming")
	}

	promptT, err := d.srv.EnqueueSteerPrompt(sessID, "Stop counting and reply with exactly: steering works.")
	if err != nil {
		d.abort("enqueue T (steer) failed: %v", err)
	}
	// The drain is synchronous, so T's interaction exists now iff it was
	// dispatched into the running turn.
	steerInteraction := d.interactionByPromptID(promptT)
	switch {
	case steeringSupported && steerInteraction == nil:
		fail("steer was held although the agent supports steering")
	case !steeringSupported && steerInteraction != nil:
		fail("steer was dispatched mid-turn although the agent cannot steer")
	default:
		log.Printf("[%s] Phase 18: ✅ steer dispatched mid-turn=%v as expected", agent, steerInteraction != nil)
	}

	if !d.waitInteractionState(promptS, complete, 75*time.Second) {
		_, state := d.findInteractionByPromptID(promptS)
		fail("steered-from turn S ended %q, want complete (a steer must not cancel it)", state)
	}
	if !d.waitInteractionState(promptT, complete, 75*time.Second) {
		_, state := d.findInteractionByPromptID(promptT)
		fail("steer T ended %q, want complete", state)
	}

	// Every text entry Zed streamed under S's request_id must survive in S's
	// stored reply: the steer must not take away output S already showed.
	if s := d.interactionByPromptID(promptS); s != nil {
		d.checkStreamedTextKept(s, fail)
	}

	// The scripted agent answers a steer with a known phrase, so the split can
	// be checked exactly: the reply belongs to T, not to S.
	if agent == "lifecycle-test-agent" {
		const steeredReply = "steer acknowledged"
		s := d.interactionByPromptID(promptS)
		t := d.interactionByPromptID(promptT)
		if s == nil || t == nil {
			fail("missing interactions for S or T")
		} else {
			if strings.Contains(s.ResponseMessage, steeredReply) {
				fail("steer reply leaked into the steered-from interaction S")
			}
			if !strings.Contains(t.ResponseMessage, steeredReply) {
				fail("steer interaction T has no steer reply (response %q)", truncate(t.ResponseMessage, 80))
			}
			if s.ResponseMessage == "" {
				fail("steered-from interaction S kept none of its pre-steer output")
			}
			// The agent published this before answering the steering request,
			// so it is S's output even though it reached Zed mid-request.
			const preSteerOutput = "output before the steer was accepted"
			if !strings.Contains(s.ResponseMessage, preSteerOutput) {
				fail("output streamed before the steer was accepted is missing from S (response %q)", truncate(s.ResponseMessage, 120))
			}
			if strings.Contains(t.ResponseMessage, preSteerOutput) {
				fail("output streamed before the steer was accepted leaked into the steer interaction T")
			}
		}
	}

	d.mu.Lock()
	d.round.phase18Checked = true
	d.round.phase18Failures = failures
	d.mu.Unlock()
	if len(failures) == 0 {
		log.Printf("[%s] Phase 18: ✅ steer delivered without cancelling the running turn", agent)
	}
}

// checkStreamedTextKept fails when a text entry that was streamed for the
// interaction's request_id is missing from its stored response entries.
func (d *testDriver) checkStreamedTextKept(in *types.Interaction, fail func(string, ...interface{})) {
	d.mu.Lock()
	streamed := map[string]string{}
	for _, evt := range d.round.events {
		if evt.EventType != "message_added" || evt.Data["request_id"] != in.ExternalAgentRequestID {
			continue
		}
		if entryType, _ := evt.Data["entry_type"].(string); entryType != "text" {
			continue
		}
		messageID, _ := evt.Data["message_id"].(string)
		content, _ := evt.Data["content"].(string)
		if strings.TrimSpace(content) != "" {
			streamed[messageID] = content
		}
	}
	d.mu.Unlock()

	var stored []struct {
		MessageID string `json:"message_id"`
		Type      string `json:"type"`
		Content   string `json:"content"`
	}
	if err := json.Unmarshal(in.ResponseEntries, &stored); err != nil && len(in.ResponseEntries) > 0 {
		fail("interaction %s: unreadable response_entries: %v", in.ID, err)
		return
	}
	kept := map[string]string{}
	for _, entry := range stored {
		kept[entry.MessageID] = entry.Content
	}
	log.Printf("Phase 18: interaction %s streamed %d text entries, stored %d entries (%d bytes response)",
		in.ID, len(streamed), len(stored), len(in.ResponseMessage))
	for messageID, content := range streamed {
		if strings.TrimSpace(kept[messageID]) == "" {
			fail("interaction %s lost streamed text entry %s (%q)", in.ID, messageID, truncate(content, 80))
		}
	}
}

// --- Per-round validation ---

// threadInteractions returns the stored interactions of the session mapped to
// a Zed thread. The store is shared across rounds and phases, so assertions
// about one turn must be scoped to its thread's session.
func (d *testDriver) threadInteractions(threadID string) []*types.Interaction {
	sessionID := d.srv.ContextMappings()[threadID]
	var out []*types.Interaction
	for _, in := range d.store.GetAllInteractions() {
		if sessionID != "" && in.SessionID == sessionID {
			out = append(out, in)
		}
	}
	return out
}

// isAgentOutput reports whether a message_added event carries something the
// agent produced. Zed also emits the thread's plan snapshot (entry_type "plan",
// content `{"steps":[]}` when empty) as a turn starts, before the prompt
// reaches the agent, so a role check alone mistakes "turn dispatched" for
// "turn streaming" and lets an interrupt land before the turn exists.
func isAgentOutput(data map[string]interface{}) bool {
	role, _ := data["role"].(string)
	entryType, _ := data["entry_type"].(string)
	content, _ := data["content"].(string)
	return role == "assistant" && entryType != "plan" && content != ""
}

// streamedBeforeCompletion counts the agent-output message_added events for
// requestID that arrived before its first message_completed.
func streamedBeforeCompletion(events []types.SyncMessage, requestID string) int {
	added := 0
	for _, evt := range events {
		if evt.Data["request_id"] != requestID {
			continue
		}
		switch evt.EventType {
		case "message_completed":
			return added
		case "message_added":
			if isAgentOutput(evt.Data) {
				added++
			}
		}
	}
	return added
}

func (d *testDriver) validateRound() roundResult {
	d.mu.Lock()
	defer d.mu.Unlock()

	agent := d.round.agentName

	log.Printf("\n==================================================")
	log.Printf("  VALIDATION: %s", agent)
	log.Printf("==================================================")

	if smokeMode {
		return d.validateSmokeRound()
	}
	if planMode {
		return d.validatePlanRound()
	}

	var errors []string

	// --- Event-level validation ---
	log.Printf("[%s] Total sync events: %d", agent, len(d.round.events))
	log.Printf("[%s] Thread IDs seen: %d", agent, len(d.round.threadIDs))
	log.Printf("[%s] Completions: %v", agent, d.round.completions)

	// Phase 1: Basic thread creation
	threadCreatedEvents := d.filterRoundEvents("thread_created")
	if len(threadCreatedEvents) < 1 {
		errors = append(errors, "Phase 1: No thread_created event")
	}
	if !d.hasRoundCompletion(d.round.reqID("phase1")) {
		errors = append(errors, "Phase 1: No message_completed for "+d.round.reqID("phase1"))
	}

	// Phase 2: Follow-up on existing thread
	if !d.hasRoundCompletion(d.round.reqID("phase2")) {
		errors = append(errors, "Phase 2: No message_completed for "+d.round.reqID("phase2"))
	}

	// Phase 3: New thread creation
	if len(d.round.threadIDs) < 2 {
		errors = append(errors, fmt.Sprintf("Phase 3: Expected at least 2 threads, got %d", len(d.round.threadIDs)))
	} else if d.round.threadIDs[0] == d.round.threadIDs[1] {
		errors = append(errors, "Phase 3: New thread has same ID as first thread!")
	} else {
		log.Printf("[%s] Phase 3: New thread created: %s", agent, truncate(d.round.threadIDs[1], 12))
	}
	if !d.hasRoundCompletion(d.round.reqID("phase3")) {
		errors = append(errors, "Phase 3: No message_completed for "+d.round.reqID("phase3"))
	}

	// Phase 4: Follow-up to non-visible thread
	if !d.hasRoundCompletion(d.round.reqID("phase4")) {
		errors = append(errors, "Phase 4: No message_completed for "+d.round.reqID("phase4"))
	}

	// Phase 5: Simulate user input
	if !d.hasRoundCompletion(d.round.reqID("phase5")) {
		errors = append(errors, "Phase 5: No message_completed for "+d.round.reqID("phase5"))
	}
	userMsgs := d.filterRoundEventsByFunc(func(e types.SyncMessage) bool {
		return e.EventType == "message_added" &&
			e.Data["role"] == "user" &&
			strings.Contains(fmt.Sprint(e.Data["content"]), "typed by the user in Zed")
	})
	if len(userMsgs) == 0 {
		errors = append(errors, "Phase 5: No message_added with role='user' containing simulated input text")
	} else {
		log.Printf("[%s] Phase 5: User message synced back to Helix", agent)
	}

	// Phase 6: query_ui_state
	expectedQueryID := fmt.Sprintf("query-phase6-%s", agent)
	if len(d.round.uiStateResponses) == 0 {
		errors = append(errors, "Phase 6: No ui_state_response received")
	} else {
		resp := d.round.uiStateResponses[0]
		queryID, _ := resp.Data["query_id"].(string)
		activeView, _ := resp.Data["active_view"].(string)
		if queryID != expectedQueryID {
			errors = append(errors, fmt.Sprintf("Phase 6: ui_state_response query_id=%q, expected %q", queryID, expectedQueryID))
		}
		if activeView == "" {
			errors = append(errors, "Phase 6: ui_state_response active_view is empty")
		} else {
			threadID, _ := resp.Data["thread_id"].(string)
			entryCount, _ := resp.Data["entry_count"].(float64) // JSON numbers are float64
			log.Printf("[%s] Phase 6: UI state - active_view=%s, thread_id=%s, entry_count=%.0f",
				agent, activeView, truncate(threadID, 12), entryCount)
		}

		// Validate the Native Agent's MCP server status. External ACP agents own
		// their MCP surface and do not necessarily expose Zed context servers in
		// ui_state_response.
		if agent == "zed-agent" {
			mcpServers, _ := resp.Data["mcp_servers"].(map[string]interface{})
			if len(mcpServers) == 0 {
				errors = append(errors, "Phase 6: ui_state_response mcp_servers is empty (expected at least slow-mcp-test)")
			} else {
				log.Printf("[%s] Phase 6: MCP servers reported: %d", agent, len(mcpServers))
				slowMcpStatus, hasSlowMcp := mcpServers["slow-mcp-test"]
				if !hasSlowMcp {
					errors = append(errors, "Phase 6: mcp_servers missing 'slow-mcp-test' server")
				} else if slowMcpStatus != "running" {
					errors = append(errors, fmt.Sprintf(
						"Phase 6: slow-mcp-test status=%q, expected 'running' (MCP server not connected)",
						slowMcpStatus))
				} else {
					log.Printf("[%s] Phase 6: slow-mcp-test MCP server is running (green/connected)", agent)
				}
				for name, status := range mcpServers {
					log.Printf("[%s]   MCP server %q: %s", agent, name, status)
				}
			}
		}

		// Validate active model
		activeModel, _ := resp.Data["active_model"].(string)
		if activeModel == "" {
			log.Printf("[%s] WARNING: Phase 6: active_model is empty (model list may not have loaded yet)", agent)
		} else {
			log.Printf("[%s] Phase 6: Active model: %s", agent, activeModel)
		}
	}

	// Phase 7: open_thread + follow-up
	if !d.hasRoundCompletion(d.round.reqID("phase7")) {
		errors = append(errors, "Phase 7: No message_completed for "+d.round.reqID("phase7"))
	}

	// Phase 8-9: mid-stream interrupt and rapid cancel
	{
		// Phase 8: mid-stream interrupt
		if d.round.phase8ThreadID == "" {
			errors = append(errors, "Phase 8: No thread ID captured (phase 8 may not have run)")
		} else {
			// Phase 9 reuses this thread, so assert the two turns by request id
			// rather than counting the thread's completions.
			if !d.hasRoundCompletion(d.round.reqID("phase8-initial")) {
				errors = append(errors, "Phase 8: the interrupted turn never completed ("+d.round.reqID("phase8-initial")+")")
			} else {
				log.Printf("[%s] Phase 8: interrupted turn completed (correct)", agent)
			}
		}
		if !d.hasRoundCompletion(d.round.reqID("phase8-interrupt")) {
			errors = append(errors, "Phase 8: No message_completed for "+d.round.reqID("phase8-interrupt"))
		}

		// Verify ordering: no assistant tokens for the interrupt arrived before the first
		// message_completed for the phase 8 thread.
		if d.round.phase8ThreadID != "" && d.hasRoundCompletion(d.round.reqID("phase8-interrupt")) {
			seenFirstCompletion := false
			orderingViolation := false
			for _, e := range d.round.events {
				threadID, _ := e.Data["acp_thread_id"].(string)
				if threadID != d.round.phase8ThreadID {
					continue
				}
				if e.EventType == "message_completed" && !seenFirstCompletion {
					seenFirstCompletion = true
				}
				if e.EventType == "message_added" && !seenFirstCompletion {
					reqID, _ := e.Data["request_id"].(string)
					if isAgentOutput(e.Data) && reqID == d.round.reqID("phase8-interrupt") {
						orderingViolation = true
					}
				}
			}
			if orderingViolation {
				errors = append(errors, "Phase 8: Interrupt assistant tokens arrived before the first message_completed (FIFO ordering violated)")
			} else {
				log.Printf("[%s] Phase 8: Ordering correct -- interrupt tokens arrived after first message_completed", agent)
			}
		}

		// Phase 9: rapid 3-turn cancel
		if d.round.phase9ThreadID == "" {
			errors = append(errors, "Phase 9: No thread ID (phase 9 may not have run)")
		} else {
			if !d.hasRoundCompletion(d.round.reqID("phase9-queue")) {
				errors = append(errors, "Phase 9: the last queued turn never completed -- thread hung")
			} else if d.round.phase9Completions < 2 {
				errors = append(errors, fmt.Sprintf(
					"Phase 9: Expected at least 2 message_completed events (got %d) -- thread may have hung",
					d.round.phase9Completions))
			} else {
				log.Printf("[%s] Phase 9: Received %d completions -- thread recovered from rapid cancel (correct)", agent, d.round.phase9Completions)
			}
		}
	}

	// Phase 10: user-created thread (multi-thread sync)
	if d.round.phase10NewThreadID == "" {
		errors = append(errors, "Phase 10: No thread ID (phase 10 may not have run)")
	} else {
		// Verify context mapping exists for the user-created thread
		mappings := d.srv.ContextMappings()
		if sessionID, ok := mappings[d.round.phase10NewThreadID]; ok {
			log.Printf("[%s] Phase 10: ✅ Session mapping: thread=%s → session=%s",
				agent, truncate(d.round.phase10NewThreadID, 12), sessionID)
		} else {
			errors = append(errors, fmt.Sprintf("Phase 10: No session mapping for user-created thread %s", truncate(d.round.phase10NewThreadID, 12)))
		}

		if !d.round.phase10WorkSessionFound {
			errors = append(errors, "Phase 10: Work session/session not created in store for user-created thread")
		} else {
			log.Printf("[%s] Phase 10: ✅ Session created in store for user-created thread", agent)
		}
	}

	// Phase 11: spectask routing
	if d.round.phase11RoutedSessionID == "" {
		errors = append(errors, "Phase 11: Routing did not run (phase 11 may not have executed)")
	} else {
		mappings := d.srv.ContextMappings()
		expectedSessionID := mappings[d.round.phase11ExpectedThreadID]
		if d.round.phase11RoutedSessionID == expectedSessionID {
			log.Printf("[%s] Phase 11: ✅ Routing picked most recently active session (%s)",
				agent, truncate(d.round.phase11RoutedSessionID, 12))
		} else {
			errors = append(errors, fmt.Sprintf("Phase 11: Routing picked session %s, expected %s (Thread B)",
				truncate(d.round.phase11RoutedSessionID, 12), truncate(expectedSessionID, 12)))
		}
		if !d.round.phase11Completed {
			errors = append(errors, "Phase 11: Routed message did not complete")
		} else {
			log.Printf("[%s] Phase 11: ✅ Routed message completed on correct session", agent)
		}
	}

	// Phase 12: reconnect test — verify message was delivered AND has content
	if !d.round.phase12Completed {
		errors = append(errors, "Phase 12: Reconnect message did not complete (Zed may not have reconnected)")
	} else {
		// Verify the interaction in the store has actual content (not response_length=0).
		// After reconnect, request_id may differ from what we sent (pickupWaitingInteraction
		// creates new mappings), so we match by prompt content within Thread A's session.
		phase12HasContent := false
		for _, i := range d.threadInteractions(d.round.threadIDs[0]) {
			if i.PromptMessage == "What is 12 + 12? Reply with just the number." && i.State == types.InteractionStateComplete {
				if len(i.ResponseMessage) > 0 {
					phase12HasContent = true
					log.Printf("[%s] Phase 12: ✅ Reconnect interaction %s has %d bytes of response", agent, truncate(i.ID, 12), len(i.ResponseMessage))
				} else {
					errors = append(errors, fmt.Sprintf("Phase 12: Interaction %s completed but response_message is EMPTY — message ID collision or history replay corruption", truncate(i.ID, 12)))
				}
				break
			}
		}
		if !phase12HasContent {
			errors = append(errors, "Phase 12: No completed interaction found with Phase 12 prompt content")
		}
	}

	// Phase 13: Helix-initiated cancel
	if !d.round.phase13TurnCancelled {
		errors = append(errors, "Phase 13: No turn_cancelled event received (cancel_current_turn may not have been processed)")
	} else {
		if d.round.phase13CancelStatus != "cancelled" {
			errors = append(errors, fmt.Sprintf("Phase 13: turn_cancelled status=%q, expected 'cancelled'", d.round.phase13CancelStatus))
		} else {
			log.Printf("[%s] Phase 13: ✅ turn_cancelled received with status=cancelled", agent)
		}
		// Verify the cancelled turn's own interaction is marked interrupted.
		phase13Interrupted := false
		for _, i := range d.threadInteractions(d.round.phase13ThreadID) {
			if i.State == types.InteractionStateInterrupted {
				phase13Interrupted = true
				log.Printf("[%s] Phase 13: ✅ Interaction %s marked as interrupted", agent, truncate(i.ID, 12))
				break
			}
		}
		if !phase13Interrupted {
			errors = append(errors, "Phase 13: the cancelled turn's interaction is not marked interrupted")
		}
	}

	// Phase 14: cancel no-op
	if !d.round.phase14TurnCancelled {
		errors = append(errors, "Phase 14: No turn_cancelled event received (noop cancel may not have been processed)")
	} else {
		if d.round.phase14CancelStatus != "noop" {
			errors = append(errors, fmt.Sprintf("Phase 14: turn_cancelled status=%q, expected 'noop'", d.round.phase14CancelStatus))
		} else {
			log.Printf("[%s] Phase 14: ✅ turn_cancelled received with status=noop", agent)
		}
	}

	// Phase 15: streaming patches arrive incrementally
	//
	// This guards against the regression fixed by `Emit EntryUpdated after
	// streaming-reveal drain so WS sync sees fresh content`. Without that
	// fix, text drained from `streaming_text_buffer.pending` into the
	// markdown entity is invisible to external_websocket_sync until the next
	// chunk arrives — so the bulk of content reaches Helix only at the
	// `Stopped` re-send right before `message_completed`. The assertions below
	// check content progress rather than provider-dependent event counts.
	if !d.hasRoundCompletion(d.round.reqID("phase15")) {
		errors = append(errors, "Phase 15: No message_completed for "+d.round.reqID("phase15"))
	} else if d.round.phase15ThreadID == "" {
		errors = append(errors, "Phase 15: No thread_created event captured (phase 15 may not have run)")
	} else {
		log.Printf("[%s] Phase 15: %d assistant message_added samples for thread=%s",
			agent, len(d.round.phase15Adds), truncate(d.round.phase15ThreadID, 12))

		// Duplicate snapshots and provider chunk cadence make a raw event count
		// nondeterministic. Require visible partial content before the terminal
		// full snapshot instead.
		if !hasIntermediatePhase15Content(d.round.phase15Adds, d.round.phase15FinalLen) {
			errors = append(errors, fmt.Sprintf(
				"Phase 15: no intermediate assistant content arrived before the final %d-byte response - streaming content was not visible before completion",
				d.round.phase15FinalLen))
		} else {
			// Assert 2: the longest gap between consecutive message_added events
			// (between the first sample and message_completed) is bounded. The
			// bug shows up as a multi-minute gap where the model is producing
			// chunks but they're not surfacing through external_websocket_sync.
			const maxGap = 20 * time.Second
			var worstGap time.Duration
			for i := 1; i < len(d.round.phase15Adds); i++ {
				gap := d.round.phase15Adds[i].ts.Sub(d.round.phase15Adds[i-1].ts)
				if gap > worstGap {
					worstGap = gap
				}
			}
			log.Printf("[%s] Phase 15: longest inter-message gap = %s (limit %s)",
				agent, worstGap, maxGap)
			if worstGap > maxGap {
				errors = append(errors, fmt.Sprintf(
					"Phase 15: longest gap between consecutive message_added events = %s (limit %s) — streaming arrival stalled",
					worstGap, maxGap))
			}

			// Assert 3: the bug pattern is "almost-everything-arrives-in-the-final-burst".
			// We catch it by asserting that NO MORE than 90% of the final content length
			// is contributed by the LAST 20% of streaming time. With the
			// streaming-reveal fix the curve is reasonably even and the final-window
			// share is well below 50%. Without the fix it pegs at ~100% (everything
			// arrives in the closing Stopped re-emit).
			//
			// We use this end-of-window threshold rather than a midpoint check
			// because some agents legitimately stream non-prose content first
			// (e.g. claude_code emits internal thinking before the prose answer
			// for long responses), which makes the midpoint metric agent-specific.
			// The "did everything land in the final burst?" question is the actual
			// regression signal we care about and works uniformly across agents.
			// Measure from the first assistant text sample, not from prompt dispatch.
			// ACP agents may emit no user-visible text while the model reasons; that
			// inference gap is not evidence that Zed's streaming-reveal drain stalled.
			if len(d.round.phase15Adds) > 0 && !d.round.phase15CompletedAt.IsZero() && d.round.phase15FinalLen > 0 {
				streamStartedAt := d.round.phase15Adds[0].ts
				totalElapsed := d.round.phase15CompletedAt.Sub(streamStartedAt)
				finalWindowStart := d.round.phase15CompletedAt.Add(-totalElapsed / 5) // last 20%

				lenBeforeFinalWindow := 0
				for _, s := range d.round.phase15Adds {
					if s.ts.After(finalWindowStart) {
						break
					}
					if s.contentLen > lenBeforeFinalWindow {
						lenBeforeFinalWindow = s.contentLen
					}
				}
				bytesInFinalWindow := d.round.phase15FinalLen - lenBeforeFinalWindow
				pctInFinalWindow := 100 * bytesInFinalWindow / d.round.phase15FinalLen
				const maxPctInFinalWindow = 90
				log.Printf("[%s] Phase 15: %d/%d bytes (%d%%) arrived in the FINAL 20%% of stream time (limit <= %d%%)",
					agent, bytesInFinalWindow, d.round.phase15FinalLen, pctInFinalWindow, maxPctInFinalWindow)
				if pctInFinalWindow > maxPctInFinalWindow {
					errors = append(errors, fmt.Sprintf(
						"Phase 15: %d%% of final content (%d/%d bytes) arrived in the LAST 20%% of stream time (limit <= %d%%) — content arrived in a single burst at the end",
						pctInFinalWindow, bytesInFinalWindow, d.round.phase15FinalLen, maxPctInFinalWindow))
				}
			}
		}
	}

	// A healthy round must never emit the terminal error used by the silent
	// watchdog. Codex runs set HELIX_ACP_SILENCE_TIMEOUT_SECS=1 so any accidental
	// global watchdog would fire during normal model reasoning.
	for _, event := range d.round.events {
		if event.EventType != "chat_response_error" {
			continue
		}
		errMsg, _ := event.Data["error"].(string)
		if strings.Contains(errMsg, "helix_silent_prompt_wedge") {
			errors = append(errors, "Silent-prompt watchdog fired during a healthy round: "+errMsg)
		}
	}

	// Thread count: at minimum 5 threads (phases 1, 3, 8, 13, 15). ACP agents that
	// don't support session reload (like Claude Code) may create additional threads
	// when follow-up messages fall through to create_new_thread (phases 4, 7, 11).
	if len(threadCreatedEvents) > 5 {
		log.Printf("[%s] Note: %d thread_created events (>5 expected for agents that don't retain sessions)",
			agent, len(threadCreatedEvents))
	}

	// Draft-emit check — DEFERRED-EMIT REGRESSION ASSERTION (Fix 1a).
	//
	// Zed's agent panel `activate_draft` creates a non-resume
	// `ConversationView` for the empty input editor every time the panel
	// is shown. Pre-Fix-1a (helixml/zed PR #56), that load_task's
	// completion handler emitted `SyncEvent::UserCreatedThread`
	// immediately for the `!is_resume` branch even though the user had
	// not typed anything. Helix recorded a phantom `helix_session` per
	// container restart, plus a duplicate Claude ACP spawn whose npm
	// exec children raced against the existing ones for the
	// `_npx/<hash>` cache → 180s context_server timeouts. Post-Fix-1a,
	// `defer_user_created_thread` registers the emit in a pending map
	// flushed only on the first user-role NewEntry — and this e2e drives
	// all phases via chat_message (which goes through
	// create_new_thread_sync → register_thread, NOT through the
	// activate_draft path), so the panel's draft never sees a user
	// message and its emit stays pending forever.
	//
	// Phase 10 injects user_created_thread directly via ProcessSyncEvent
	// (bypasses WebSocket entirely), so it does not increment this
	// counter — see roundState.spontaneousUserCreatedThreadCount doc.
	//
	// To verify this assertion's regression power: revert
	// `defer_user_created_thread` calls in conversation_view.rs and
	// acp/thread_view.rs back to immediate
	// `send_websocket_event(SyncEvent::UserCreatedThread {…})` and
	// re-run; this assertion will fail with the draft thread's UUID
	// in the diagnostic.
	//
	// Full diagnosis: helix/design/2026-05-13-mcp-cache-contention-and-duplicate-claude-spawn.md
	if d.round.spontaneousUserCreatedThreadCount > 0 {
		errors = append(errors, fmt.Sprintf(
			"Draft-emit check: received %d spontaneous user_created_thread event(s) — Zed agent panel's draft ConversationView is emitting UserCreatedThread eagerly instead of deferring until first user message. Phantom acp_thread_id(s): %v. See helixml/zed PR #56 / helix/design/2026-05-13-mcp-cache-contention-and-duplicate-claude-spawn.md",
			d.round.spontaneousUserCreatedThreadCount,
			d.round.spontaneousUserCreatedThreadIDs,
		))
	} else {
		log.Printf("[%s] Draft-emit check: 0 spontaneous user_created_thread events — Fix 1a deferred-emit working as expected", agent)
	}

	// Claude process count — LIVE CLAUDE PROCESS COUNT (Fix 1b regression).
	//
	// Counts how many `claude --output-format` processes are alive in
	// the test container right now. Each ACP `new_session()` call against
	// the Claude wrapper spawns one Claude child; the wrapper itself
	// (npm exec @agentclientprotocol/claude-agent-acp) is shared across
	// sessions. So the live Claude count == number of distinct Claude
	// ACP sessions that haven't been disposed.
	//
	// EXPECTATION: this number should equal the number of distinct
	// thread_created events we observed for the current agent's round
	// (one Claude per real conversation thread). If it's HIGHER than
	// expected, the agent panel's draft `activate_draft` is spawning
	// extra Claude processes on top of the user's actual conversations
	// — that's the Fix 1b regression we're guarding against. Each extra
	// Claude brings its own MCP child tree and contends for the npm
	// `_npx/<hash>` cache, eventually surfacing as 180s
	// `chrome-devtools/github context server failed to start` timeouts
	// in long-running spec_tasks.
	//
	// The expected count tolerates ONE Claude beyond the round's real threads:
	// it has always included Phase 10's synthetic thread, which Zed never sees
	// and so never spawns a Claude for. One ambient draft Claude therefore
	// passes; the live claude lane on Helix main is green with this slack.
	// Tightening it to len(threadIDs) needs a live claude run first. Background:
	// helix/design/2026-05-13-mcp-cache-contention-and-duplicate-claude-spawn.md
	if agent == "claude" {
		liveClaudes, err := countLiveClaudeProcesses()
		if err != nil {
			errors = append(errors, fmt.Sprintf("Claude process count: failed to count Claude processes: %v", err))
		} else {
			expectedClaudes := len(d.round.threadIDs) + 1 // see the slack note above
			log.Printf("[%s] Claude process count: %d live Claude processes (expected %d)", agent, liveClaudes, expectedClaudes)
			if liveClaudes > expectedClaudes {
				extra := liveClaudes - expectedClaudes
				errors = append(errors, fmt.Sprintf(
					"Claude process count (Fix 1b regression): %d Claude processes alive but only %d real conversation threads exist (%d extras). Likely the agent panel's `activate_draft` is spawning a Claude for the empty input editor before the user types. Each extra Claude child brings its own MCP server tree and contends for the `_npx/<hash>` cache → 180s context_server timeouts in long-running spec_tasks. Fix 1b (defer connection.new_session() until first user input in draft) is not yet implemented; once it lands this assertion will pass without the +1 ambient draft. See helix/design/2026-05-13-mcp-cache-contention-and-duplicate-claude-spawn.md.",
					liveClaudes, expectedClaudes, extra,
				))
			}
		}
	}

	// --- MCP TOOLS WAIT VALIDATION (first round only) ---
	if d.currentRoundIdx == 0 {
		log.Println("\n--------------------------------------------------")
		log.Printf("  [%s] MCP TOOLS WAIT VALIDATION", agent)
		log.Println("--------------------------------------------------")

		if agent == "lifecycle-test-agent" {
			log.Printf("[%s] Not applicable: deterministic lifecycle agent has no MCP capability", agent)
		} else if !d.round.phase1SlowMCPToolCalled {
			errors = append(errors, "MCP tools wait: the first turn did not complete slow_mcp_test_tool")
		} else {
			log.Printf("[%s] MCP tools wait: first turn completed slow_mcp_test_tool", agent)
		}
	}

	// --- STREAMING VALIDATION ---
	log.Println("\n--------------------------------------------------")
	log.Printf("  [%s] STREAMING VALIDATION", agent)
	log.Println("--------------------------------------------------")

	completionPhases := []string{
		d.round.reqID("phase1"), d.round.reqID("phase2"), d.round.reqID("phase3"),
		d.round.reqID("phase4"), d.round.reqID("phase5"), d.round.reqID("phase7"),
		d.round.reqID("phase15"),
	}
	for _, reqID := range completionPhases {
		if !d.hasRoundCompletion(reqID) {
			continue // a missing completion is reported by the phase's own check
		}
		if added := streamedBeforeCompletion(d.round.events, reqID); added > 0 {
			log.Printf("[%s] Streaming %s: %d message_added before message_completed", agent, reqID, added)
		} else {
			errors = append(errors, fmt.Sprintf("Streaming %s: no assistant message_added arrived before message_completed", reqID))
		}
	}

	// Phase 16: production queue path — busy-defer + deliver-when-idle.
	if !d.round.phase16Deferred {
		errors = append(errors, "Phase 16: interrupt=false was NOT held while busy (concurrent dispatch)")
	}
	if !d.round.phase16Delivered {
		errors = append(errors, "Phase 16: deferred queue message was never delivered once idle")
	}
	// Phase 17: production queue path — interrupt cancels + delivers.
	if !d.round.phase17Interrupted {
		errors = append(errors, "Phase 17: interrupt=true did NOT cancel the running turn")
	}
	if !d.round.phase17Delivered {
		errors = append(errors, "Phase 17: interrupt queue message was never delivered")
	}
	// Phase 18: production queue path — steer.
	if !d.round.phase18Checked {
		errors = append(errors, "Phase 18: steer phase never ran")
	}
	for _, failure := range d.round.phase18Failures {
		errors = append(errors, "Phase 18: "+failure)
	}

	// --- SUMMARY ---
	passed := len(errors) == 0
	if !passed {
		fmt.Println()
		for _, e := range errors {
			log.Printf("[%s] FAIL: %s", agent, e)
		}
	} else {
		fmt.Println()
		log.Printf("[%s] Phase 1: Basic thread creation - PASSED", agent)
		log.Printf("[%s] Phase 2: Follow-up on existing thread - PASSED", agent)
		log.Printf("[%s] Phase 3: New thread via WebSocket - PASSED", agent)
		log.Printf("[%s] Phase 4: Follow-up to non-visible thread - PASSED", agent)
		log.Printf("[%s] Phase 5: Zed -> Helix user message sync - PASSED", agent)
		log.Printf("[%s] Phase 6: Query UI state - PASSED", agent)
		log.Printf("[%s] Phase 7: Open thread + follow-up - PASSED", agent)
		log.Printf("[%s] Phase 8: Mid-stream interrupt - PASSED", agent)
		log.Printf("[%s] Phase 9: Rapid 3-turn cancel - PASSED", agent)
		log.Printf("[%s] Phase 10: User-created thread - PASSED", agent)
		log.Printf("[%s] Phase 11: Spectask routing - PASSED", agent)
		log.Printf("[%s] Phase 12: Reconnect test - PASSED", agent)
		log.Printf("[%s] Phase 13: Helix-initiated cancel - PASSED", agent)
		log.Printf("[%s] Phase 14: Cancel no-op - PASSED", agent)
		log.Printf("[%s] Phase 15: Streaming patches arrive incrementally - PASSED", agent)
		log.Printf("[%s] Phase 16: Queue busy-defer (production path) - PASSED", agent)
		log.Printf("[%s] Phase 17: Queue interrupt (production path) - PASSED", agent)
	}

	totalCompletions := 0
	for _, v := range d.round.completions {
		totalCompletions += len(v)
	}
	log.Printf("[%s] Total threads: %d, Total completions: %d",
		agent, len(d.round.threadIDs), totalCompletions)

	// Dump all sync events when a round fails for CI diagnostics
	if !passed {
		log.Printf("\n--------------------------------------------------")
		log.Printf("  [%s] SYNC EVENT DUMP (round failed — %d events)", agent, len(d.round.events))
		log.Printf("--------------------------------------------------")
		for idx, ev := range d.round.events {
			data, _ := json.Marshal(ev.Data)
			dataStr := string(data)
			if len(dataStr) > 200 {
				dataStr = dataStr[:200] + "..."
			}
			log.Printf("[%s] event %3d: type=%-25s data=%s", agent, idx, ev.EventType, dataStr)
		}
	}

	return roundResult{agentName: agent, passed: passed, errors: errors}
}

// validateStore runs cross-round store state validation (sessions, interactions).
func (d *testDriver) validateStore() bool {
	d.mu.Lock()
	defer d.mu.Unlock()

	log.Println("\n==================================================")
	log.Println("  STORE STATE VALIDATION (production handlers)")
	log.Println("==================================================")

	var errors []string

	sessions := d.store.GetAllSessions()
	interactions := d.store.GetAllInteractions()

	log.Printf("[store] Sessions in store: %d", len(sessions))
	log.Printf("[store] Interactions in store: %d", len(interactions))

	// Each round creates 5 threads (phases 1, 3, 8, 13, 15) = 5 sessions per round.
	// Smoke mode runs one phase, so one thread/session per round.
	perRoundSessions := 5
	if smokeMode || planMode {
		perRoundSessions = 1
	}
	expectedSessions := perRoundSessions * len(d.agentRounds)
	if len(sessions) < expectedSessions {
		errors = append(errors, fmt.Sprintf("Expected at least %d sessions (%d rounds * %d per round), got %d",
			expectedSessions, len(d.agentRounds), perRoundSessions, len(sessions)))
	}

	// Check that sessions have ZedThreadID metadata
	sessionsWithThread := 0
	for _, s := range sessions {
		if s.Metadata.ZedThreadID != "" {
			sessionsWithThread++
			log.Printf("[store] Session %s: ZedThreadID=%s, Owner=%s, Name=%q",
				truncate(s.ID, 12), truncate(s.Metadata.ZedThreadID, 12), s.Owner, s.Name)
		}
	}
	if sessionsWithThread < expectedSessions {
		errors = append(errors, fmt.Sprintf("Expected at least %d sessions with ZedThreadID, got %d", expectedSessions, sessionsWithThread))
	}

	// Check completed/interrupted interactions.
	// Phases 8 and 9 include mid-stream interrupt tests where the agent may be
	// cancelled while executing tool calls (before generating any text). Those
	// interactions legitimately end up complete with ResponseMessage="" and only
	// tool_call entries. Phase 13 interactions are marked as "interrupted" via
	// the cancel_current_turn protocol.
	completedInteractions := 0
	completedWithContent := 0
	interruptedInteractions := 0
	for _, i := range interactions {
		if i.State == types.InteractionStateInterrupted {
			interruptedInteractions++
			log.Printf("[store] Interaction %s: interrupted (phase 13 cancel_current_turn)", truncate(i.ID, 12))
			continue
		}
		if i.State != types.InteractionStateComplete {
			continue
		}
		completedInteractions++

		if i.ResponseMessage == "" {
			// Check if this was interrupted during tool use (has tool_call entries but no text).
			// This is expected for phases 8 and 9 cancellations.
			interrupted := false
			if len(i.ResponseEntries) > 0 {
				var entries []struct {
					Type string `json:"type"`
				}
				if err := json.Unmarshal(i.ResponseEntries, &entries); err == nil {
					hasText := false
					for _, e := range entries {
						if e.Type == "text" {
							hasText = true
							break
						}
					}
					if !hasText {
						interrupted = true
					}
				}
			}
			if interrupted {
				log.Printf("[store] Interaction %s: complete, interrupted during tool use (no text — expected for phases 8/9)",
					truncate(i.ID, 12))
			} else {
				// Truly empty — no entries at all. This is also expected for turns
				// cancelled before generating any output (e.g. rapid cancel in phase 9).
				log.Printf("[store] Interaction %s: complete with no content (cancelled before output — expected for phases 8/9)",
					truncate(i.ID, 12))
			}
			continue
		}

		// Interaction has text content — validate it properly.
		completedWithContent++
		log.Printf("[store] Completed interaction %s: %d bytes response, session=%s",
			truncate(i.ID, 12), len(i.ResponseMessage), truncate(i.SessionID, 12))

		if len(i.ResponseEntries) == 0 {
			errors = append(errors, fmt.Sprintf("Interaction %s: has ResponseMessage but no ResponseEntries",
				truncate(i.ID, 12)))
		} else {
			var entries []struct {
				Type      string `json:"type"`
				Content   string `json:"content"`
				MessageID string `json:"message_id"`
			}
			if err := json.Unmarshal(i.ResponseEntries, &entries); err != nil {
				errors = append(errors, fmt.Sprintf("Interaction %s: failed to parse ResponseEntries: %v",
					truncate(i.ID, 12), err))
			} else {
				hasText := false
				for _, e := range entries {
					if e.Type == "text" {
						hasText = true
					}
					if e.Type != "text" && e.Type != "tool_call" && e.Type != "plan" {
						errors = append(errors, fmt.Sprintf("Interaction %s: unexpected entry type %q",
							truncate(i.ID, 12), e.Type))
					}
					if e.Content == "" {
						errors = append(errors, fmt.Sprintf("Interaction %s: entry %s has empty content",
							truncate(i.ID, 12), e.MessageID))
					}
				}
				if !hasText {
					errors = append(errors, fmt.Sprintf("Interaction %s: has ResponseMessage but no 'text' entries in ResponseEntries",
						truncate(i.ID, 12)))
				}
			}
		}
	}

	// Expect at least 8 completed interactions per round — a floor below the
	// 10 sources listed, because a cancelled or absorbed turn may not complete:
	//   - Phase 1:  thread_created → new session + interaction
	//   - Phase 2:  sendChatMessageToExternalAgent creates interaction for follow-up
	//   - Phase 3:  thread_created → new session + interaction
	//   - Phase 4:  sendChatMessageToExternalAgent creates interaction for follow-up
	//   - Phase 5:  message_added(role=user) → on-the-fly interaction
	//   - Phase 7:  sendChatMessageToExternalAgent creates interaction for follow-up
	//   - Phase 8:  thread_created → new session + interaction
	//   - Phase 9:  on-the-fly interaction (from user interrupt)
	//   - Phase 11: sendChatMessageToExternalAgent via spectask routing
	//   - Phase 15: thread_created → new session + interaction (streaming-cadence)
	// Smoke mode runs a single turn per round, so one of each.
	perRoundCompleted := 8
	if smokeMode {
		perRoundCompleted = 1
	} else if planMode {
		perRoundCompleted = 2
	}
	expectedCompleted := perRoundCompleted * len(d.agentRounds)
	if completedInteractions < expectedCompleted {
		errors = append(errors, fmt.Sprintf("Expected at least %d completed interactions, got %d", expectedCompleted, completedInteractions))
	}

	// Expect at least 8 interactions WITH content per round.
	expectedWithContent := perRoundCompleted * len(d.agentRounds)
	if completedWithContent < expectedWithContent {
		errors = append(errors, fmt.Sprintf("Expected at least %d completed interactions with content, got %d (accumulation may be broken)",
			expectedWithContent, completedWithContent))
	}

	// --- ACCUMULATION VALIDATION ---
	log.Println("\n--------------------------------------------------")
	log.Println("  ACCUMULATION VALIDATION")
	log.Println("--------------------------------------------------")

	sort.Slice(interactions, func(a, b int) bool {
		return interactions[a].SessionID < interactions[b].SessionID
	})

	for _, i := range interactions {
		if i.State == types.InteractionStateComplete && i.ResponseMessage != "" {
			log.Printf("[store] Interaction %s (session %s): %d bytes, lastMsgID=%s, offset=%d",
				truncate(i.ID, 12), truncate(i.SessionID, 12),
				len(i.ResponseMessage), truncate(i.LastZedMessageID, 12), i.LastZedMessageOffset)
		}
	}

	// --- RESPONSE ENTRIES ISOLATION VALIDATION ---
	// Verify that follow-up interactions don't accumulate response_entries from
	// previous interactions in the same session. This detects the bug where Zed's
	// flush_streaming_throttle resends ALL entries in the ACP thread and the
	// accumulator treats old entries as new, ballooning response_entries.
	log.Println("\n--------------------------------------------------")
	log.Println("  RESPONSE ENTRIES ISOLATION VALIDATION")
	log.Println("--------------------------------------------------")

	// Group interactions by session
	sessionInteractions := make(map[string][]*types.Interaction)
	for _, i := range interactions {
		if i.State == types.InteractionStateComplete && len(i.ResponseEntries) > 0 {
			sessionInteractions[i.SessionID] = append(sessionInteractions[i.SessionID], i)
		}
	}

	isolationChecked := 0
	for sessionID, ints := range sessionInteractions {
		if len(ints) < 2 {
			continue // Need at least 2 interactions to check isolation
		}

		// Sort by creation time
		sort.Slice(ints, func(a, b int) bool {
			return ints[a].Created.Before(ints[b].Created)
		})

		// Collect message_ids from each interaction
		type parsedEntry struct {
			MessageID string `json:"message_id"`
			Type      string `json:"type"`
			Content   string `json:"content"`
		}

		// Helix's accumulator identifies an entry by message_id and content.
		// Agents may reuse a message ID for different content across turns.
		previousEntries := make(map[responseEntryKey]string)
		for _, inter := range ints {
			var entries []parsedEntry
			if err := json.Unmarshal(inter.ResponseEntries, &entries); err != nil {
				continue
			}

			// Check for leakage: does this interaction contain message_ids from a previous one?
			for _, e := range entries {
				// Plan snapshots intentionally use the stable ID "plan" in every
				// interaction so a new snapshot replaces the old one in place.
				// Their content, not the ID, is turn-scoped.
				if e.MessageID == "" || e.Type == "plan" {
					continue
				}
				if ownerID, leaked := responseEntryLeak(previousEntries, e.MessageID, e.Content); leaked {
					errors = append(errors, fmt.Sprintf(
						"ISOLATION VIOLATION: Interaction %s (session %s) repeats message_id %q with content from earlier interaction %s — response_entries leaked across interactions",
						truncate(inter.ID, 12), truncate(sessionID, 12), e.MessageID, truncate(ownerID, 12)))
				}
			}

			// Register this interaction's message_ids
			for _, e := range entries {
				if e.MessageID != "" && e.Type != "plan" {
					previousEntries[responseEntryKey{messageID: e.MessageID, content: e.Content}] = inter.ID
				}
			}
			isolationChecked++
		}
	}
	if isolationChecked > 0 {
		log.Printf("[store] Response entries isolation: checked %d interactions across %d sessions with follow-ups",
			isolationChecked, len(sessionInteractions))
	}

	// --- THREAD TITLE VALIDATION ---
	log.Println("\n--------------------------------------------------")
	log.Println("  THREAD TITLE VALIDATION")
	log.Println("--------------------------------------------------")

	updatedNames := 0
	for _, s := range sessions {
		if s.Name != "" && s.Name != "New Conversation" && s.Name != "New Chat" {
			updatedNames++
			log.Printf("[store] Session %s name: %q", truncate(s.ID, 12), s.Name)
		}
	}
	if updatedNames > 0 {
		log.Printf("[store] Thread title -> session name sync: %d sessions updated", updatedNames)
	} else {
		log.Println("[store] No thread title updates (Zed may not generate titles for short prompts)")
	}

	if len(errors) > 0 {
		fmt.Println()
		for _, e := range errors {
			log.Printf("[store] FAIL: %s", e)
		}
		return false
	}

	log.Printf("\n[store] Store state: Sessions and interactions created correctly - PASSED")
	log.Printf("[store] Accumulation: %d interactions with content (interrupted/cancelled: %d) - PASSED",
		completedWithContent, completedInteractions-completedWithContent)
	log.Println("[store] Structured entries: ResponseEntries populated for content-bearing interactions - PASSED")
	return true
}

// --- helpers ---

func (d *testDriver) filterRoundEvents(eventType string) []types.SyncMessage {
	var out []types.SyncMessage
	for _, e := range d.round.events {
		if e.EventType == eventType {
			out = append(out, e)
		}
	}
	return out
}

func (d *testDriver) filterRoundEventsByFunc(fn func(types.SyncMessage) bool) []types.SyncMessage {
	var out []types.SyncMessage
	for _, e := range d.round.events {
		if fn(e) {
			out = append(out, e)
		}
	}
	return out
}

func (d *testDriver) hasRoundCompletion(requestID string) bool {
	for _, e := range d.round.events {
		if e.EventType == "message_completed" && e.Data["request_id"] == requestID {
			return true
		}
	}
	return false
}

func truncate(s string, n int) string {
	if len(s) <= n {
		return s
	}
	return s[:n] + "..."
}

// --- main ---

func main() {
	// Determine which agents to test. Default: zed-agent only (backwards compatible).
	// Set E2E_AGENTS="zed-agent,claude" to test multiple agents.
	agentsStr := os.Getenv("E2E_AGENTS")
	var agents []string
	if agentsStr != "" {
		for _, a := range strings.Split(agentsStr, ",") {
			a = strings.TrimSpace(a)
			if a != "" {
				agents = append(agents, a)
			}
		}
	}
	if len(agents) == 0 {
		agents = []string{"zed-agent"}
	}

	log.Printf("[test-server] Agent rounds: %v", agents)

	// Create in-memory store and no-op pubsub
	store := memorystore.New()
	ps := pubsub.NewNoop()

	// Seed a session matching HELIX_SESSION_ID so the production handler
	// can look it up. In production, sessions always exist before Zed connects
	// (created by spectask/session creation flow). Without this, handlers like
	// handleUserCreatedThread fail with "session not found" because they call
	// GetSession(agentSessionID) expecting a real session.
	seedSessionID := os.Getenv("HELIX_SESSION_ID")
	if seedSessionID == "" {
		seedSessionID = "ses_e2e-test-session-001"
	}
	seedSession := types.Session{
		ID:      seedSessionID,
		Name:    "E2E Test Seed Session",
		Created: time.Now(),
		Updated: time.Now(),
		Owner:   "e2e-test-user",
		Mode:    types.SessionModeInference,
		Type:    types.SessionTypeText,
	}
	if _, err := store.CreateSession(context.Background(), seedSession); err != nil {
		log.Fatalf("[test-server] Failed to create seed session: %v", err)
	}
	log.Printf("[test-server] Created seed session: %s", seedSessionID)

	// Create HelixAPIServer with production handlers + in-memory store
	srv := server.NewTestServer(store, ps)

	// Create test driver
	driver := newTestDriver(srv, store, agents)

	// Register sync event hook so test driver observes all events
	srv.SetSyncEventHook(driver.syncEventCallback)

	// Port file for Zed to discover the server
	portFile := "/tmp/mock_helix_port"

	// Register the REAL production WebSocket handler
	http.HandleFunc("/api/v1/external-agents/sync", func(w http.ResponseWriter, r *http.Request) {
		// Set up user mapping for the agent before the handler runs.
		// Extract agent_id the same way the production handler does.
		agentID := r.URL.Query().Get("session_id")
		if agentID == "" {
			agentID = r.URL.Query().Get("agent_id")
		}
		if agentID != "" {
			srv.SetExternalAgentUserMapping(agentID, "e2e-test-user")
			driver.mu.Lock()
			driver.agentID = agentID
			driver.mu.Unlock()
			log.Printf("[test-server] Agent connecting: %s", agentID)
		}

		// Delegate to the REAL production handler
		srv.ExternalAgentSyncHandler()(w, r)
	})
	if smokeMode {
		http.HandleFunc("/v1/chat/completions", smokeChatCompletionHandler)
	}

	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		log.Fatalf("[test-server] Listen error: %v", err)
	}
	port := listener.Addr().(*net.TCPAddr).Port
	log.Printf("[test-server] Listening on ws://127.0.0.1:%d", port)
	log.Println("[test-server] Using REAL HelixAPIServer handlers with in-memory store")

	// Write then rename, so run_e2e.sh (which starts Zed the moment the file
	// exists) never reads a half-written port.
	if err := os.WriteFile(portFile+".tmp", []byte(fmt.Sprintf("%d", port)), 0644); err != nil {
		log.Fatalf("[test-server] Failed to write port file: %v", err)
	}
	if err := os.Rename(portFile+".tmp", portFile); err != nil {
		log.Fatalf("[test-server] Failed to publish port file: %v", err)
	}

	go func() {
		if err := http.Serve(listener, nil); err != nil {
			log.Printf("[test-server] Server error: %v", err)
		}
	}()

	// run_e2e.sh owns the run's time budget and hands the server a slightly
	// shorter one, so the server's own timeout (which dumps round state) fires
	// before the script kills it.
	timeoutSecs, err := strconv.Atoi(os.Getenv("E2E_SERVER_TIMEOUT_SECS"))
	if err != nil || timeoutSecs <= 0 {
		log.Fatalf("[test-server] E2E_SERVER_TIMEOUT_SECS must be a positive integer, got %q", os.Getenv("E2E_SERVER_TIMEOUT_SECS"))
	}
	timeout := time.Duration(timeoutSecs) * time.Second

	select {
	case <-driver.done:
	case <-time.After(timeout):
		driver.abort("overall timeout after %s", timeout)
	}

	// Validate store state (cross-round)
	storeOK := driver.validateStore()

	// Print final summary
	log.Println("\n##################################################")
	log.Println("  FINAL RESULTS")
	log.Println("##################################################")

	allPassed := storeOK
	for _, r := range driver.roundResults {
		status := "PASSED"
		if !r.passed {
			status = "FAILED"
			allPassed = false
		}
		log.Printf("  [%s] %s", r.agentName, status)
		for _, e := range r.errors {
			log.Printf("    FAIL: %s", e)
		}
	}
	if storeOK {
		log.Println("  [store] PASSED")
	} else {
		log.Println("  [store] FAILED")
	}

	if allPassed {
		log.Printf("\n[test-server] ALL TESTS PASSED (%d agent rounds, production handlers, in-memory store)", len(agents))
		os.Exit(0)
	} else {
		os.Exit(1)
	}
}

// countLiveClaudeProcesses returns the number of `claude --output-format`
// processes currently alive in the test container. Each ACP `new_session()`
// against the Claude wrapper spawns one such process; the wrapper itself
// (npm exec @agentclientprotocol/claude-agent-acp) is shared across
// sessions. Used by round validation to assert there are no extra "draft" Claude
// processes spawned by the agent panel beyond the real conversation
// threads the test created.
func countLiveClaudeProcesses() (int, error) {
	out, err := exec.Command("ps", "-eo", "args").Output()
	if err != nil {
		return 0, fmt.Errorf("ps failed: %w", err)
	}
	count := 0
	for _, line := range strings.Split(string(out), "\n") {
		if strings.Contains(line, "claude --output-format") {
			count++
		}
	}
	return count, nil
}
