# A 122 BPM deep house sketch: four independent live_loops.
# Re-run with edits to any one loop to hot-swap it without stopping the others.
use_bpm 122

live_loop :kick do
  sample :bd_haus, amp: 0.8
  sleep 1
end

live_loop :hats, sync: :kick do
  sleep 0.5
  sample :drum_cymbal_closed, amp: 0.25, rate: 1.2
  sleep 0.5
end

live_loop :bass, sync: :kick do
  use_synth :fm
  notes = (ring :a1, :a1, :c2, :e2)
  play notes.tick, release: 0.3, amp: 0.5, divisor: 1, depth: 2
  sleep 0.5
end

live_loop :chords, sync: :kick do
  use_synth :hollow
  with_fx :reverb, room: 0.8 do
    play chord(:a3, :minor7), release: 3.5, amp: 0.4
  end
  sleep 4
end
