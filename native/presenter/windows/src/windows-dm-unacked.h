// The held input items takeUnackedInput() returns after INPUT fenced (docs/direct.md §10.2, §13.5), kept free of
// Windows APIs so windows-harness/unacked-test.cc covers it with a fake endpoint.
#pragma once

#include <cstddef>
#include <cstdint>
#include <deque>
#include <optional>
#include <utility>
#include <vector>

namespace rdx_windows {

constexpr size_t kMaxUnackedItems = 64;     // dm_input_unacked carries at most 64 items (§13.6)
constexpr size_t kMaxHeldInputItems = 80;   // INPUT_OUTSTANDING 16 + INPUT_WAITING 64 (§10.3)

enum class UnackedTake { kItem, kEnd, kNotFenced };

// Drains every held item and returns the newest kMaxUnackedItems, oldest first; nullopt before the fence. A lane that
// failed full holds more than the replay carries. Cutting the oldest is the safe side of that: an up whose down is cut
// is dropped in the new lease (§10.2 rule 6), whereas a replayed down whose up is cut would stay pressed on the host.
template <typename Item, typename Take>
std::optional<std::vector<Item>> TakeNewestUnacked(Take&& take) {
  std::deque<Item> items;
  for (size_t taken = 0; taken < kMaxHeldInputItems; ++taken) {
    Item item{};
    const UnackedTake status = take(item);
    if (status == UnackedTake::kNotFenced && taken == 0) return std::nullopt;
    if (status != UnackedTake::kItem) break;
    items.push_back(std::move(item));
    if (items.size() > kMaxUnackedItems) items.pop_front();
  }
  return std::vector<Item>(std::make_move_iterator(items.begin()), std::make_move_iterator(items.end()));
}

}  // namespace rdx_windows
