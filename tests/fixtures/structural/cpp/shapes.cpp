module Shapes;
import :Box;

namespace shapes::solid {
static void Helper(Box& box, const std::shared_ptr<Lid>& lid)
{
    box.Fill(1);
    lid->Close();
    Log("filled");
}

Box::Box(int width, int height) : Width_(width), Lid_(nullptr) {}
Box::~Box() = default;

void Box::Draw() const
{
    Lid_->Close();
    this->Width();
    Width();
    Sides_.size();
    Width_ + 1;
    auto other = std::make_unique<Box>(3);
    other->Fill(1, 0.5f);
    auto unknown = Find();
    unknown->Fill(2);
    Box local(4);
    local.Fill(3);
    for (const Lid& each : Lids()) each.Close();
    Side side = Side::Top;
    int Width_ = 2;
    Width_ + 3;
}

int Area(const Box& box) { return box.Width() * std::max(box.Width(), 1); }

template <typename T>
T Twice(T value) { return value.Twice(); }
}

int shapes::solid::Lid::Count = 0;
void shapes::solid::Lid::Close() const {}
